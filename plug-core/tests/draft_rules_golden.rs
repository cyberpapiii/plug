//! The daemon's rules the app checks a draft against before sending it, in
//! `testdata/draft_rules.json`. The app reads the same file
//! (`DraftRulesTests` in the app), so a rule changed on one side fails a test
//! until the other side follows.

use std::path::PathBuf;

use plug_core::clients::ConnectArgs;
use plug_core::config::{Config, DownstreamAuthMode, EventsConfig, ServerConfig, WatchConfig};
use plug_core::config::{TransportType, server_from_segment, server_segment};
use plug_core::downstream_identity::{CUSTOM_CLIENT_PREFIX, link_target_key};
use plug_core::ipc::LiveSessionTransport;
use plug_core::openapi::{CALLS_AT_ONCE, MAX_OPERATIONS};
use plug_core::operator::{OperatorMutation, apply_operator_mutation};
use plug_core::reload::restart_only_changes;
use plug_core::types::LazyToolSetting;

/// Every value of the daemon's enums that the app holds as enums too.
#[derive(serde::Deserialize)]
struct Words {
    tool_loading: Vec<LazyToolSetting>,
    sign_in: Vec<DownstreamAuthMode>,
    server_transport: Vec<TransportType>,
    session_transport: Vec<LiveSessionTransport>,
}

#[derive(serde::Deserialize)]
struct Rules {
    api_operation_limit: usize,
    accounts: Vec<Account>,
    custom_client_prefix: String,
    custom_clients: Vec<CustomClient>,
    refused_custom_targets: Vec<String>,
    server_segments: Vec<Segment>,
    renames: Vec<Rename>,
    connect_arguments: Vec<Connect>,
    watch_names: Vec<WatchName>,
    expirations: Vec<Expiration>,
    words: Words,
    tool_loading_restart_key: String,
    api_calls_at_once: usize,
}

#[derive(serde::Deserialize)]
struct Segment {
    server: String,
    segment: Option<String>,
}

#[derive(serde::Deserialize)]
struct Rename {
    from: String,
    to: String,
    accepted: bool,
}

#[derive(serde::Deserialize)]
struct Connect {
    client: Option<String>,
    server: Option<String>,
    arguments: Vec<String>,
}

#[derive(serde::Deserialize)]
struct WatchName {
    name: String,
}

#[derive(serde::Deserialize)]
struct Expiration {
    setting: String,
    accepted: bool,
}

#[derive(serde::Deserialize)]
struct Account {
    server: String,
    account: String,
    name: Option<String>,
}

#[derive(serde::Deserialize)]
struct CustomClient {
    target: Option<String>,
}

fn rules() -> Rules {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../testdata/draft_rules.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse")
}

fn remote_server() -> ServerConfig {
    toml::from_str("transport = \"http\"\nurl = \"https://example.test/mcp\"\n").unwrap()
}

#[test]
fn an_api_server_takes_the_shared_number_of_operations() {
    assert_eq!(rules().api_operation_limit, MAX_OPERATIONS);
    assert_eq!(rules().api_calls_at_once, CALLS_AT_ONCE);
}

#[test]
fn an_account_is_named_by_the_shared_rule() {
    for case in rules().accounts {
        let path = plug_core::paths::test::scratch("draft-rules").join("config.toml");
        let server = remote_server();
        apply_operator_mutation(
            &path,
            OperatorMutation::AddServer {
                name: case.server.clone(),
                server,
            },
        )
        .unwrap();
        let added = apply_operator_mutation(
            &path,
            OperatorMutation::AddAccount {
                server: case.server,
                account: case.account.clone(),
            },
        )
        .ok()
        .and_then(|(_, result)| result.server)
        .map(|server| server.name);
        assert_eq!(added, case.name, "account {:?}", case.account);
    }
}

#[test]
fn a_custom_client_key_follows_the_shared_rule() {
    let rules = rules();
    assert_eq!(rules.custom_client_prefix, CUSTOM_CLIENT_PREFIX);
    for target in rules
        .custom_clients
        .into_iter()
        .filter_map(|case| case.target)
    {
        assert_eq!(link_target_key(&target).as_deref(), Some(target.as_str()));
    }
    for target in rules.refused_custom_targets {
        assert_eq!(link_target_key(&target), None, "{target}");
    }
}

#[test]
fn a_server_has_the_shared_address() {
    for case in rules().server_segments {
        assert_eq!(
            server_segment(&case.server),
            case.segment,
            "{}",
            case.server
        );
        if let Some(segment) = case.segment {
            assert_eq!(server_from_segment(&segment), Some(case.server));
        }
    }
}

#[test]
fn a_server_is_renamed_by_the_shared_rule() {
    for case in rules().renames {
        let path = plug_core::paths::test::scratch("draft-renames").join("config.toml");
        for name in ["workspace", "gmail"] {
            apply_operator_mutation(
                &path,
                OperatorMutation::AddServer {
                    name: name.to_string(),
                    server: remote_server(),
                },
            )
            .unwrap();
        }
        let renamed = apply_operator_mutation(
            &path,
            OperatorMutation::RenameServer {
                old_name: case.from,
                new_name: case.to.clone(),
            },
        );
        assert_eq!(renamed.is_ok(), case.accepted, "{:?}", case.to);
    }
}

#[test]
fn a_connector_runs_with_the_shared_arguments() {
    for case in rules().connect_arguments {
        assert_eq!(
            ConnectArgs::parse(&case.arguments),
            Some(ConnectArgs {
                client: case.client.as_deref(),
                server: case.server.as_deref(),
            })
        );
    }
}

fn watch(name: &str) -> WatchConfig {
    toml::from_str(&format!(
        "name = \"{name}\"\nserver = \"mail\"\ntool = \"list\"\n"
    ))
    .unwrap()
}

#[test]
fn a_watch_takes_the_shared_names() {
    for case in rules().watch_names {
        let events = EventsConfig {
            watch: vec![watch(&case.name)],
            ..Default::default()
        };
        assert!(events.validate().is_empty(), "{:?}", events.validate());
    }
}

#[test]
fn an_event_expires_by_the_shared_settings() {
    for case in rules().expirations {
        let events = EventsConfig {
            watch: vec![watch("inbox")],
            expiration: [("mail.inbox".to_string(), case.setting.clone())].into(),
        };
        assert_eq!(
            events.validate().is_empty(),
            case.accepted,
            "{:?}",
            case.setting
        );
    }
}

#[test]
fn tool_loading_waits_for_a_restart_under_the_shared_key() {
    let old = Config::default();
    let mut new = old.clone();
    new.lazy_tools
        .clients
        .insert("codex-cli".to_string(), LazyToolSetting::Bridge);
    assert_eq!(
        restart_only_changes(&old, &new),
        [rules().tool_loading_restart_key]
    );
}

/// The matches name every value, so a new one does not build until it is
/// counted here and added to the shared list.
#[test]
fn the_app_knows_every_word() {
    let words = rules().words;
    let mut seen = [0; 4];
    for word in &words.tool_loading {
        seen[0] |= match word {
            LazyToolSetting::Auto => 1,
            LazyToolSetting::Standard => 2,
            LazyToolSetting::Native => 4,
            LazyToolSetting::Bridge => 8,
        };
    }
    for word in &words.sign_in {
        seen[1] |= match word {
            DownstreamAuthMode::Auto => 1,
            DownstreamAuthMode::None => 2,
            DownstreamAuthMode::Bearer => 4,
            DownstreamAuthMode::Oauth => 8,
        };
    }
    for word in &words.server_transport {
        seen[2] |= match word {
            TransportType::Stdio => 1,
            TransportType::Http => 2,
            TransportType::Sse => 4,
            TransportType::OpenApi => 8,
        };
    }
    for word in &words.session_transport {
        seen[3] |= match word {
            LiveSessionTransport::DaemonProxy => 1,
            LiveSessionTransport::Http => 2,
        };
    }
    assert_eq!(seen, [15, 15, 15, 3]);
}
