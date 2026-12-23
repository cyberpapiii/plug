//! What changed between two configs, and what each change takes. The engine's
//! `reload_config` applies it.

use std::collections::HashSet;

use crate::config::{Config, HttpConfig, ServerConfig, UpstreamProtocolMode};

#[derive(Debug, Clone)]
pub(crate) struct ConfigDiff {
    pub added: Vec<(String, ServerConfig)>,
    pub removed: Vec<String>,
    /// Servers to stop and start again with their new config.
    pub changed: Vec<(String, ServerConfig)>,
    /// Servers that keep running, including those in `updated`.
    pub unchanged: Vec<String>,
    /// Running servers whose new settings apply without a restart.
    pub updated: Vec<(String, ServerConfig)>,
    /// Whether non-server settings changed (bind address, prefix, etc.).
    pub settings_changed: bool,
    /// Settings that take effect only when Plug restarts.
    pub restart_required: Vec<String>,
}

/// What a change to one server's settings takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ServerChange {
    None,
    /// Applies to the running server: its call limits, circuit breaker,
    /// tool names and groups, and health interval.
    Live,
    /// The server is stopped and started again.
    Restart,
}

/// Classify every field of [`ServerConfig`]. The destructuring names each
/// one, so a field added to the config does not compile until it is
/// classified here.
pub(crate) fn server_change(old: &ServerConfig, new: &ServerConfig) -> ServerChange {
    let ServerConfig {
        command,
        args,
        env,
        enabled,
        transport,
        protocol_mode,
        url,
        auth_token,
        auth,
        oauth_client_id,
        oauth_scopes,
        timeout_secs,
        call_timeout_secs,
        max_concurrent,
        health_check_interval_secs,
        circuit_breaker_enabled,
        tool_renames,
        tool_groups,
        sandbox,
        spec,
        operations,
        token_in,
    } = new;
    let restart = *command != old.command
        || *args != old.args
        || *env != old.env
        || *enabled != old.enabled
        || *transport != old.transport
        || *protocol_mode != old.protocol_mode
        || *url != old.url
        || *auth_token != old.auth_token
        || *auth != old.auth
        || *oauth_client_id != old.oauth_client_id
        || *oauth_scopes != old.oauth_scopes
        || *timeout_secs != old.timeout_secs
        || *call_timeout_secs != old.call_timeout_secs
        || *sandbox != old.sandbox
        || *spec != old.spec
        || *operations != old.operations
        || *token_in != old.token_in;
    let live = *max_concurrent != old.max_concurrent
        || *health_check_interval_secs != old.health_check_interval_secs
        || *circuit_breaker_enabled != old.circuit_breaker_enabled
        || *tool_renames != old.tool_renames
        || *tool_groups != old.tool_groups;
    if restart {
        ServerChange::Restart
    } else if live {
        ServerChange::Live
    } else {
        ServerChange::None
    }
}

pub(crate) fn diff_configs(old: &Config, new: &Config) -> ConfigDiff {
    let old_names: HashSet<&String> = old.servers.keys().collect();
    let new_names: HashSet<&String> = new.servers.keys().collect();

    let added: Vec<(String, ServerConfig)> = new_names
        .difference(&old_names)
        .map(|name| ((*name).clone(), new.servers[*name].clone()))
        .collect();

    let removed: Vec<String> = old_names
        .difference(&new_names)
        .map(|name| (*name).clone())
        .collect();

    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let mut updated = Vec::new();
    let changed_stores = changed_stores(old, new);

    for name in old_names.intersection(&new_names) {
        let old_cfg = &old.servers[*name];
        let new_cfg = &new.servers[*name];
        let gate_change_requires_renegotiation = old.modern_upstream_enabled
            != new.modern_upstream_enabled
            && (old_cfg.protocol_mode != UpstreamProtocolMode::Legacy
                || new_cfg.protocol_mode != UpstreamProtocolMode::Legacy);
        // A running server holds the value its store gave when it started,
        // or the reference as text when that store did not exist yet.
        let store_changed = changed_stores
            .iter()
            .any(|store| crate::secrets::names_store(new_cfg, store));
        let change = server_change(old_cfg, new_cfg);
        if change == ServerChange::Restart || gate_change_requires_renegotiation || store_changed {
            changed.push(((*name).clone(), new_cfg.clone()));
        } else {
            unchanged.push((*name).clone());
            if change == ServerChange::Live {
                updated.push(((*name).clone(), new_cfg.clone()));
            }
        }
    }

    let (restart_only, live_settings_changed) = settings_changes(old, new);
    let settings_changed = !restart_only.is_empty() || live_settings_changed;
    let restart_required = restart_only
        .into_iter()
        .map(|setting| format!("{setting} changed (restart required)"))
        .collect();

    ConfigDiff {
        added,
        removed,
        changed,
        unchanged,
        updated,
        settings_changed,
        restart_required,
    }
}

/// The `[secrets.stores]` ids added, removed or edited.
fn changed_stores<'a>(old: &'a Config, new: &'a Config) -> Vec<&'a str> {
    let (old, new) = (&old.secrets.stores, &new.secrets.stores);
    old.keys()
        .chain(new.keys().filter(|id| !old.contains_key(*id)))
        .filter(|id| old.get(*id) != new.get(*id))
        .map(String::as_str)
        .collect()
}

/// The settings outside `servers` that changed: by name, those read only
/// when Plug starts, and whether any that apply live did. The destructuring
/// names every field of [`Config`] and [`HttpConfig`], so a field added to
/// either does not compile until it is classified here as live or
/// restart-only.
fn settings_changes(old: &Config, new: &Config) -> (Vec<&'static str>, bool) {
    let Config {
        log_level,
        prefix_delimiter,
        enable_prefix,
        // Read by each reload's server starts.
        startup_concurrency,
        tool_filter_enabled,
        tool_description_max_chars,
        tool_search_threshold,
        meta_tool_mode,
        lazy_tools,
        priority_tools,
        // Applied by `Engine::reload_config`.
        disabled_tools,
        clients,
        secrets,
        modern_upstream_enabled,
        // Watches and supervision policy are read from the live config.
        events,
        supervision,
        // Classified per server by `server_change`.
        servers: _,
        http,
    } = new;
    let HttpConfig {
        slack_events,
        // Applied by `Engine::reload_config`.
        modern_downstream_enabled,
        auth_mode,
        public_base_url,
        oauth_scopes,
        bind_address,
        port,
        allowed_origins,
        tls_cert_path,
        tls_key_path,
        session_timeout_secs,
        max_sessions,
        sse_channel_capacity,
    } = http;

    let old_http = &old.http;
    let live = *startup_concurrency != old.startup_concurrency
        || *disabled_tools != old.disabled_tools
        || *clients != old.clients
        || *secrets != old.secrets
        || *modern_upstream_enabled != old.modern_upstream_enabled
        || *events != old.events
        || *supervision != old.supervision
        || *modern_downstream_enabled != old_http.modern_downstream_enabled;
    let restart = [
        ("log_level", *log_level != old.log_level),
        ("http.bind_address", *bind_address != old_http.bind_address),
        ("http.port", *port != old_http.port),
        (
            "http.allowed_origins",
            *allowed_origins != old_http.allowed_origins,
        ),
        ("http.auth_mode", *auth_mode != old_http.auth_mode),
        (
            "http.public_base_url",
            *public_base_url != old_http.public_base_url,
        ),
        ("http.oauth_scopes", *oauth_scopes != old_http.oauth_scopes),
        (
            "http.tls_cert_path",
            *tls_cert_path != old_http.tls_cert_path,
        ),
        ("http.tls_key_path", *tls_key_path != old_http.tls_key_path),
        ("http.slack_events", *slack_events != old_http.slack_events),
        (
            "http.session_timeout_secs",
            *session_timeout_secs != old_http.session_timeout_secs,
        ),
        ("http.max_sessions", *max_sessions != old_http.max_sessions),
        (
            "http.sse_channel_capacity",
            *sse_channel_capacity != old_http.sse_channel_capacity,
        ),
        (
            "prefix_delimiter",
            *prefix_delimiter != old.prefix_delimiter,
        ),
        ("enable_prefix", *enable_prefix != old.enable_prefix),
        (
            "tool_filter_enabled",
            *tool_filter_enabled != old.tool_filter_enabled,
        ),
        (
            "tool_description_max_chars",
            *tool_description_max_chars != old.tool_description_max_chars,
        ),
        (
            "tool_search_threshold",
            *tool_search_threshold != old.tool_search_threshold,
        ),
        ("meta_tool_mode", *meta_tool_mode != old.meta_tool_mode),
        ("lazy_tools", *lazy_tools != old.lazy_tools),
        ("priority_tools", *priority_tools != old.priority_tools),
    ]
    .into_iter()
    .filter(|(_, changed)| *changed)
    .map(|(setting, _)| setting)
    .collect();
    (restart, live)
}

/// The settings outside `servers` that differ between `old` and `new` and
/// take effect only when Plug starts again, by their names in the config
/// file. Asked of the config Plug started with and the one on disk, it says
/// whether a restart would change anything.
pub fn restart_only_changes(old: &Config, new: &Config) -> Vec<&'static str> {
    settings_changes(old, new).0
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReloadReport {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub unchanged: Vec<String>,
    pub settings_changed: bool,
    pub restart_required: Vec<String>,
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ServerConfig};

    #[test]
    fn only_settings_read_at_start_wait_for_a_restart() {
        let old = Config::default();
        let mut new = old.clone();
        new.lazy_tools.clients.insert(
            "codex-cli".to_string(),
            crate::types::LazyToolSetting::Bridge,
        );
        new.http.public_base_url = Some("https://plug.example.com".to_string());
        // These two apply at once.
        new.http.modern_downstream_enabled = true;
        new.modern_upstream_enabled = true;
        assert_eq!(
            restart_only_changes(&old, &new),
            ["http.public_base_url", "lazy_tools"]
        );
        assert!(restart_only_changes(&new, &new).is_empty());
    }

    fn make_server(command: &str) -> ServerConfig {
        ServerConfig {
            command: Some(command.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn diff_detects_added_server() {
        let old = Config::default();
        let mut new = Config::default();
        new.servers.insert("github".into(), make_server("npx"));

        let diff = diff_configs(&old, &new);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].0, "github");
        assert!(diff.removed.is_empty());
        assert!(diff.changed.is_empty());
    }

    #[test]
    fn diff_detects_removed_server() {
        let mut old = Config::default();
        old.servers.insert("github".into(), make_server("npx"));
        let new = Config::default();

        let diff = diff_configs(&old, &new);
        assert!(diff.added.is_empty());
        assert_eq!(diff.removed, vec!["github"]);
        assert!(diff.changed.is_empty());
    }

    #[test]
    fn diff_detects_changed_server() {
        let mut old = Config::default();
        old.servers.insert("github".into(), make_server("npx"));

        let mut new = Config::default();
        new.servers.insert("github".into(), make_server("node"));

        let diff = diff_configs(&old, &new);
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].0, "github");
    }

    #[test]
    fn diff_detects_unchanged_server() {
        let mut old = Config::default();
        old.servers.insert("github".into(), make_server("npx"));

        let mut new = Config::default();
        new.servers.insert("github".into(), make_server("npx"));

        let diff = diff_configs(&old, &new);
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        assert!(diff.changed.is_empty());
        assert_eq!(diff.unchanged, vec!["github"]);
    }

    #[test]
    fn protocol_mode_or_live_gate_change_targets_only_affected_upstreams() {
        let mut old = Config::default();
        old.servers.insert("legacy".into(), make_server("legacy"));
        let mut auto = make_server("auto");
        auto.protocol_mode = UpstreamProtocolMode::Auto;
        old.servers.insert("auto".into(), auto.clone());

        let mut enabled = old.clone();
        enabled.modern_upstream_enabled = true;
        let diff = diff_configs(&old, &enabled);
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].0, "auto");
        assert_eq!(diff.unchanged, vec!["legacy"]);
        assert!(diff.settings_changed);

        let mut forced_modern = old.clone();
        forced_modern
            .servers
            .get_mut("legacy")
            .expect("legacy config")
            .protocol_mode = UpstreamProtocolMode::Modern;
        let diff = diff_configs(&old, &forced_modern);
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].0, "legacy");
    }

    #[test]
    fn a_store_change_restarts_only_the_servers_that_name_it() {
        let store = |command: &str| crate::config::CommandStoreConfig {
            command: vec![command.into(), "{name}".into()],
            timeout_secs: 5,
        };
        let mut old = Config::default();
        let mut vaulted = make_server("vaulted");
        vaulted.env.insert("TOKEN".into(), "vault:token".into());
        old.servers.insert("vaulted".into(), vaulted);
        let mut tokened = make_server("tokened");
        tokened.auth_token = Some("vault:bearer".to_string().into());
        old.servers.insert("tokened".into(), tokened);
        old.servers.insert("plain".into(), make_server("plain"));
        old.secrets.stores.insert("other".into(), store("other"));

        let changed = |new: &Config| {
            let mut names: Vec<_> = diff_configs(&old, new)
                .changed
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            names.sort();
            names
        };
        let mut added = old.clone();
        added.secrets.stores.insert("vault".into(), store("get"));
        assert_eq!(changed(&added), ["tokened", "vaulted"]);

        let mut edited = added.clone();
        edited.secrets.stores.insert("vault".into(), store("fetch"));
        let restarted = diff_configs(&added, &edited);
        assert_eq!(restarted.changed.len(), 2);
        assert_eq!(restarted.unchanged, vec!["plain"]);

        let removed = diff_configs(&added, &old);
        assert_eq!(removed.changed.len(), 2);

        let mut unrelated = old.clone();
        unrelated
            .secrets
            .stores
            .insert("other".into(), store("else"));
        assert!(changed(&unrelated).is_empty());
    }

    /// Each setting read only when Plug starts is reported by its own name,
    /// and a setting the engine applies live is not.
    #[test]
    fn startup_only_settings_say_a_restart_is_needed() {
        type Edit = fn(&mut Config);
        let restart_only: [(&str, Edit); 21] = [
            ("enable_prefix", |c| c.enable_prefix = false),
            ("log_level", |c| c.log_level = "debug".into()),
            ("prefix_delimiter", |c| c.prefix_delimiter = ".".into()),
            ("tool_filter_enabled", |c| {
                c.tool_filter_enabled = !c.tool_filter_enabled
            }),
            ("tool_description_max_chars", |c| {
                c.tool_description_max_chars = Some(7)
            }),
            ("tool_search_threshold", |c| c.tool_search_threshold = 7),
            ("meta_tool_mode", |c| c.meta_tool_mode = !c.meta_tool_mode),
            ("lazy_tools", |c| {
                c.lazy_tools.mode = crate::types::LazyToolSetting::Bridge
            }),
            ("http.bind_address", |c| {
                c.http.bind_address = "0.0.0.0".into()
            }),
            ("http.port", |c| c.http.port = 4321),
            ("http.allowed_origins", |c| {
                c.http.allowed_origins = vec!["https://claude.ai".into()]
            }),
            ("http.slack_events", |c| {
                c.http.slack_events = Some(crate::config::SlackEventsConfig {
                    team_id: "T1".into(),
                    app_id: "A1".into(),
                    owner_user_id: "U1".into(),
                    dot_user_id: "U2".into(),
                    subscriber_client_id: "client".into(),
                    owner_proof_until: None,
                })
            }),
            ("http.max_sessions", |c| c.http.max_sessions = 7),
            ("http.sse_channel_capacity", |c| {
                c.http.sse_channel_capacity = 7
            }),
            ("http.auth_mode", |c| {
                c.http.auth_mode = crate::config::DownstreamAuthMode::Bearer
            }),
            ("http.public_base_url", |c| {
                c.http.public_base_url = Some("https://plug.example".into())
            }),
            ("http.oauth_scopes", |c| {
                c.http.oauth_scopes = Some(vec!["tools:read".into()])
            }),
            ("http.tls_cert_path", |c| {
                c.http.tls_cert_path = Some("cert.pem".into())
            }),
            ("http.tls_key_path", |c| {
                c.http.tls_key_path = Some("key.pem".into())
            }),
            ("http.session_timeout_secs", |c| {
                c.http.session_timeout_secs = 60
            }),
            ("priority_tools", |c| {
                c.priority_tools = vec!["plug__search_tools".into()]
            }),
        ];
        for (setting, edit) in restart_only {
            let old = Config::default();
            let mut new = old.clone();
            edit(&mut new);
            let diff = diff_configs(&old, &new);
            assert_eq!(
                diff.restart_required,
                [format!("{setting} changed (restart required)")],
                "{setting}"
            );
            assert!(diff.settings_changed, "{setting}");
        }

        let live: [Edit; 6] = [
            |c| c.startup_concurrency = 1,
            |c| c.disabled_tools = vec!["figma__get_file".into()],
            |c| c.supervision.enabled = !c.supervision.enabled,
            |c| c.http.modern_downstream_enabled = true,
            |c| {
                c.clients
                    .insert("cursor".into(), crate::config::ClientSettings::default());
            },
            |c| {
                c.events.watch.push(crate::config::WatchConfig {
                    name: "issues".into(),
                    server: "github".into(),
                    tool: "list_issues".into(),
                    arguments: Default::default(),
                    every_secs: 300,
                    allow_writes: false,
                });
            },
        ];
        for edit in live {
            let old = Config::default();
            let mut new = old.clone();
            edit(&mut new);
            let diff = diff_configs(&old, &new);
            assert!(diff.restart_required.is_empty());
            assert!(diff.settings_changed);
        }
    }

    #[test]
    fn diff_env_change_triggers_restart() {
        let mut old = Config::default();
        let mut srv = make_server("npx");
        srv.env.insert("KEY".into(), "old".into());
        old.servers.insert("github".into(), srv);

        let mut new = Config::default();
        let mut srv = make_server("npx");
        srv.env.insert("KEY".into(), "new".into());
        new.servers.insert("github".into(), srv);

        let diff = diff_configs(&old, &new);
        assert_eq!(diff.changed.len(), 1);
    }

    #[test]
    fn a_change_is_live_or_needs_a_restart() {
        let old = make_server("npx");
        let mut live = old.clone();
        live.health_check_interval_secs = 5;
        live.max_concurrent = 3;
        live.circuit_breaker_enabled = false;
        live.tool_renames.insert("a".into(), "b".into());
        assert_eq!(server_change(&old, &live), ServerChange::Live);
        assert_eq!(server_change(&old, &old.clone()), ServerChange::None);

        let mut sandboxed = old.clone();
        sandboxed.sandbox = Some(Default::default());
        assert_eq!(server_change(&old, &sandboxed), ServerChange::Restart);

        let mut config = Config::default();
        config.servers.insert("github".into(), old);
        let mut edited = config.clone();
        edited.servers.insert("github".into(), live);
        let diff = diff_configs(&config, &edited);
        assert!(diff.changed.is_empty());
        assert_eq!(diff.unchanged, vec!["github"]);
        assert_eq!(diff.updated.len(), 1);
    }
}
