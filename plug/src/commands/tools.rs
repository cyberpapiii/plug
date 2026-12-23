use dialoguer::console::style;
use dialoguer::{MultiSelect, Select};

use crate::OutputFormat;
use crate::commands::config::load_editable_config;
use crate::ui::{
    can_prompt_interactively, cli_prompt_theme, print_banner, print_info_line, print_label_value,
    print_success_line,
};
use crate::views::tools::{
    ToolInventoryGroup, ToolInventoryItem, print_empty_tool_inventory, print_tool_inventory,
    tools_json,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(clap::Subcommand)]
pub(crate) enum ToolCommands {
    /// Switch tools off for every client
    #[command(name = "off", alias = "disable")]
    Disable {
        /// Switch off every tool from this server
        #[arg(long)]
        server: Option<String>,
        /// Tool names or glob patterns, such as `github__delete_*`
        patterns: Vec<String>,
    },
    /// Switch tools back on
    #[command(name = "on", alias = "enable")]
    Enable {
        /// Switch on every tool from this server
        #[arg(long)]
        server: Option<String>,
        /// Tool names or glob patterns, such as `github__delete_*`
        patterns: Vec<String>,
    },
    /// List the tools that are off
    #[command(name = "off-list", alias = "disabled")]
    Disabled,
}

pub(crate) async fn cmd_tool_command(
    config_path: Option<&std::path::PathBuf>,
    command: ToolCommands,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    match command {
        ToolCommands::Disabled => cmd_tool_disabled(config_path, output),
        ToolCommands::Disable { server, patterns } => {
            let patterns = tool_patterns_for_server(config_path, server, patterns, false).await?;
            cmd_tool_disable(config_path, patterns).await
        }
        ToolCommands::Enable { server, patterns } => {
            let patterns = tool_patterns_for_server(config_path, server, patterns, true).await?;
            cmd_tool_enable(config_path, patterns).await
        }
    }
}

/// The patterns to change: those given, or every tool of `server`. An
/// offline `--config` file has no tool list to go by.
async fn tool_patterns_for_server(
    config_path: Option<&std::path::PathBuf>,
    server: Option<String>,
    patterns: Vec<String>,
    enabling: bool,
) -> anyhow::Result<Vec<String>> {
    let Some(server) = server else {
        return Ok(patterns);
    };
    if !patterns.is_empty() {
        anyhow::bail!("pass either patterns or `--server`, not both");
    }
    let (_, config) = load_editable_config(config_path)?;
    if !config.servers.contains_key(&server) {
        anyhow::bail!("unknown server `{server}`");
    }
    let listed = if config_path.is_some() {
        if !config.enable_prefix {
            anyhow::bail!(
                "tool names carry no server prefix in this config; name the tools instead"
            );
        }
        None
    } else {
        crate::service::ensure_started(None).await?;
        match crate::ipc_client::request(plug_core::ipc::IpcRequest::ListTools)
            .await
            .map_err(crate::ipc_client::IpcClientError::without_code)?
        {
            plug_core::ipc::IpcResponse::Tools { tools } => Some(tools),
            other => return Err(crate::ipc_client::unexpected(other)),
        }
    };
    let listed: Option<Vec<_>> = listed.as_ref().map(|tools| {
        tools
            .iter()
            .map(|tool| plug_core::tool_naming::ListedTool {
                name: &tool.name,
                server: &tool.server_id,
            })
            .collect()
    });
    let patterns =
        plug_core::tool_naming::server_tool_patterns(&config, &server, listed.as_deref(), enabling);
    if patterns.is_empty() {
        anyhow::bail!("`{server}` lists no tools right now; name the tools instead");
    }
    Ok(patterns)
}

/// Turn each pattern on or off through the mutation every config edit
/// takes, returning the disabled patterns afterwards.
async fn set_patterns_enabled(
    config_path: Option<&std::path::PathBuf>,
    patterns: &[String],
    enabled: bool,
) -> anyhow::Result<Vec<String>> {
    let mut disabled = Vec::new();
    for pattern in patterns {
        let result = crate::commands::apply_operator_mutation(
            config_path,
            plug_core::operator::OperatorMutation::SetToolEnabled {
                tool: pattern.clone(),
                enabled,
            },
        )
        .await?;
        disabled = result.disabled_tools.unwrap_or_default();
    }
    Ok(disabled)
}

pub(crate) async fn prompt_tool_actions(
    config_path: Option<&std::path::PathBuf>,
) -> anyhow::Result<bool> {
    let options = ["Done", "Disable tools", "Enable tools", "Show disabled"];
    let selection = Select::with_theme(&cli_prompt_theme())
        .with_prompt("Choose action")
        .items(options)
        .default(0)
        .interact_opt()?;

    match selection {
        Some(1) => {
            cmd_tool_disable(config_path, Vec::new()).await?;
            Ok(true)
        }
        Some(2) => {
            cmd_tool_enable(config_path, Vec::new()).await?;
            Ok(true)
        }
        Some(3) => {
            cmd_tool_disabled(config_path, &OutputFormat::Text)?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

pub(crate) fn cmd_tool_disabled(
    config_path: Option<&std::path::PathBuf>,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    let (path, config) = load_editable_config(config_path)?;

    if matches!(output, OutputFormat::Json) {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": path,
                "disabled_tools": config.disabled_tools,
            }))?
        );
        return Ok(());
    }

    print_banner(
        "◆",
        "Disabled tools",
        "Configured exact names and wildcard patterns",
    );
    print_label_value("Path", style(path.display()).dim());
    if config.disabled_tools.is_empty() {
        println!();
        print_info_line("No disabled tool patterns configured.");
        return Ok(());
    }
    println!();
    for pattern in config.disabled_tools {
        println!("  {} {}", style("·").dim(), pattern);
    }
    Ok(())
}

pub(crate) async fn cmd_tool_disable(
    config_path: Option<&std::path::PathBuf>,
    mut patterns: Vec<String>,
) -> anyhow::Result<()> {
    let (_, config) = load_editable_config(config_path)?;

    if patterns.is_empty() {
        if crate::service::ensure_started(config_path).await? {
            print_info_line("Started background service.");
        }
        let mut all_tools: Vec<String> = if let Ok(plug_core::ipc::IpcResponse::Tools { tools }) =
            crate::ipc_client::request(plug_core::ipc::IpcRequest::ListTools).await
        {
            tools
                .into_iter()
                .filter(|tool| tool.server_id != plug_core::tool_naming::INTERNAL_SERVER_ID)
                .map(|tool| tool.name)
                .collect()
        } else {
            Vec::new()
        };
        all_tools.sort();
        all_tools.dedup();
        if all_tools.is_empty() {
            anyhow::bail!("no live tools available to disable");
        }

        let selections = MultiSelect::with_theme(&cli_prompt_theme())
            .with_prompt("Select tools to disable")
            .items(&all_tools)
            .interact()?;
        patterns = selections
            .into_iter()
            .map(|index| all_tools[index].clone())
            .collect();
        if patterns.is_empty() {
            return Ok(());
        }
    }

    let before = config.disabled_tools;
    let after = set_patterns_enabled(config_path, &patterns, false).await?;
    let added = after
        .iter()
        .filter(|pattern| !before.contains(pattern))
        .count();
    if added == 0 {
        print_info_line("No new disabled tool patterns were added.");
    } else {
        print_success_line(format!("Disabled {added} tool pattern(s)."));
    }
    Ok(())
}

pub(crate) async fn cmd_tool_enable(
    config_path: Option<&std::path::PathBuf>,
    mut patterns: Vec<String>,
) -> anyhow::Result<()> {
    let (_, config) = load_editable_config(config_path)?;
    if config.disabled_tools.is_empty() {
        print_info_line("No disabled tool patterns configured.");
        return Ok(());
    }

    if patterns.is_empty() {
        let selections = MultiSelect::with_theme(&cli_prompt_theme())
            .with_prompt("Select disabled patterns to re-enable")
            .items(&config.disabled_tools)
            .defaults(&vec![false; config.disabled_tools.len()])
            .interact()?;
        patterns = selections
            .into_iter()
            .map(|index| config.disabled_tools[index].clone())
            .collect();
        if patterns.is_empty() {
            return Ok(());
        }
    }

    let before = config.disabled_tools.len();
    let after = set_patterns_enabled(config_path, &patterns, true).await?;
    let removed = before.saturating_sub(after.len());
    if removed == 0 {
        print_info_line("No matching disabled tool patterns were found.");
    } else {
        print_success_line(format!("Re-enabled {removed} tool pattern(s)."));
    }
    Ok(())
}

pub(crate) async fn cmd_tool_list(
    config_path: Option<&std::path::PathBuf>,
    output: &OutputFormat,
    verbose: u8,
    server: Option<&str>,
) -> anyhow::Result<()> {
    let interactive = matches!(output, OutputFormat::Text) && can_prompt_interactively();

    loop {
        let (status_availability, runtime_status) = crate::ipc_client::query(
            plug_core::ipc::IpcRequest::Status,
            |response| match response {
                plug_core::ipc::IpcResponse::Status { servers, .. } => Some(servers),
                _ => None,
            },
        )
        .await;
        let config = load_editable_config(config_path)
            .ok()
            .map(|(_, config)| config);
        let configured_server_count = config
            .as_ref()
            .map(|config| config.servers.len())
            .unwrap_or(0);
        let runtime_available = status_availability.runtime_available();
        let runtime_servers = runtime_status.unwrap_or_default();
        let (tools_availability, tools_result) =
            crate::ipc_client::query(plug_core::ipc::IpcRequest::ListTools, |response| {
                match response {
                    plug_core::ipc::IpcResponse::Tools { tools } => Some(
                        tools
                            .into_iter()
                            .filter(|tool| {
                                tool.server_id != plug_core::tool_naming::INTERNAL_SERVER_ID
                            })
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                }
            })
            .await;
        let all_tools = tools_result.unwrap_or_default();
        let inventory_availability = if runtime_available {
            tools_availability
        } else {
            status_availability
        };
        let inventory_available = inventory_availability.runtime_available();

        let delimiter = config.as_ref().map_or_else(
            || plug_core::config::Config::default().prefix_delimiter,
            |config| config.prefix_delimiter.clone(),
        );
        let mut tools_by_prefix: BTreeMap<String, ToolInventoryGroup> = BTreeMap::new();
        for t in &all_tools {
            let (prefix, tool_name) =
                if let Some((prefix, tool_name)) = t.name.split_once(delimiter.as_str()) {
                    (prefix.to_string(), tool_name.to_string())
                } else {
                    (t.server_id.clone(), t.name.clone())
                };
            tools_by_prefix
                .entry(prefix)
                .or_default()
                .push(ToolInventoryItem {
                    name: tool_name,
                    server_id: t.server_id.clone(),
                    title: t.title.clone(),
                    description: t.description.clone(),
                    icons: t.icons.clone(),
                    risk: t.risk.clone(),
                    source: t.source.clone(),
                    upstream: t.upstream.clone(),
                    trust: t.trust.clone(),
                });
        }

        if let Some(filter) = server {
            tools_by_prefix
                .retain(|prefix, tools| group_matches(prefix, &tools[0].server_id, filter));
            if tools_by_prefix.is_empty() && inventory_available {
                anyhow::bail!(
                    "no server or tool group named `{filter}`; run `plug tools` to see them"
                );
            }
        }
        let tool_count: usize = tools_by_prefix.values().map(Vec::len).sum();
        let server_count = tools_by_prefix
            .values()
            .flat_map(|tools| tools.iter().map(|tool| tool.server_id.as_str()))
            .collect::<BTreeSet<_>>()
            .len();

        match output {
            OutputFormat::Json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&tools_json(
                        &tools_by_prefix,
                        inventory_availability,
                        tool_count,
                        server_count,
                    ))?
                );
                return Ok(());
            }
            OutputFormat::Text => {
                if tools_by_prefix.is_empty() {
                    print_empty_tool_inventory(
                        inventory_available,
                        inventory_availability.daemon_reachable(),
                        configured_server_count,
                        &runtime_servers,
                    );
                    return Ok(());
                }
                let disabled_count = config
                    .as_ref()
                    .map(|config| config.disabled_tools.len())
                    .unwrap_or(0);
                print_tool_inventory(
                    tools_by_prefix,
                    tool_count,
                    server_count,
                    disabled_count,
                    server.is_none(),
                    verbose,
                );
            }
        }

        if !interactive {
            break;
        }
        println!();
        if !prompt_tool_actions(config_path).await? {
            break;
        }
        println!();
    }
    Ok(())
}

/// `plug tools workspace` matches the server id; `plug tools gmail` matches
/// one of the tool groups a server exposes under its own prefix.
fn group_matches(prefix: &str, server_id: &str, filter: &str) -> bool {
    server_id.eq_ignore_ascii_case(filter) || prefix.eq_ignore_ascii_case(filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_filter_matches_server_or_group_ignoring_case() {
        assert!(group_matches("Gmail", "workspace", "workspace"));
        assert!(group_matches("Gmail", "workspace", "gmail"));
        assert!(!group_matches("Gmail", "workspace", "slack"));
    }

    fn config_file(label: &str, config: &plug_core::config::Config) -> std::path::PathBuf {
        let path = plug_core::paths::test::scratch(&format!("tools-{label}")).join("config.toml");
        plug_core::operator::persist_config_atomic(&path, config).expect("write config");
        path
    }

    /// Offline there is no tool list, so a server's patterns are the
    /// prefixes the router names its tools under, group rules included,
    /// with the configured delimiter.
    #[tokio::test]
    async fn offline_server_patterns_follow_the_routers_naming() {
        let mut config = plug_core::config::Config {
            prefix_delimiter: "::".to_string(),
            ..Default::default()
        };
        for name in ["workspace", "slack"] {
            config.servers.insert(
                name.to_string(),
                plug_core::config::ServerConfig {
                    command: Some("true".to_string()),
                    ..Default::default()
                },
            );
        }
        let path = config_file("delimiter", &config);
        let patterns = |server: &str| {
            tool_patterns_for_server(Some(&path), Some(server.to_string()), Vec::new(), false)
        };

        assert_eq!(patterns("slack").await.expect("slack"), ["Slack::*"]);
        let workspace = patterns("workspace").await.expect("workspace");
        for expected in ["Gmail::*", "GoogleDrive::*", "Workspace::*"] {
            assert!(
                workspace.iter().any(|pattern| pattern == expected),
                "{workspace:?}"
            );
        }
        let unknown = patterns("github").await.expect_err("unknown server");
        assert!(unknown.to_string().contains("github"), "{unknown}");
    }

    /// Turning a server off and on again leaves the other servers' tools as
    /// they were, and takes off its tools that were off by name too.
    #[tokio::test]
    async fn a_server_goes_off_and_on_whole() {
        let mut config = plug_core::config::Config {
            disabled_tools: vec!["Gmail__send_message".to_string(), "Slack__post".to_string()],
            ..Default::default()
        };
        config.servers.insert(
            "workspace".to_string(),
            plug_core::config::ServerConfig {
                command: Some("true".to_string()),
                ..Default::default()
            },
        );
        let path = config_file("whole", &config);
        let server = || Some("workspace".to_string());

        let off = ToolCommands::Disable {
            server: server(),
            patterns: Vec::new(),
        };
        cmd_tool_command(Some(&path), off, &OutputFormat::Text)
            .await
            .expect("off");
        let (_, written) = load_editable_config(Some(&path)).expect("reload");
        assert!(written.disabled_tools.contains(&"Gmail__*".to_string()));

        let on = ToolCommands::Enable {
            server: server(),
            patterns: Vec::new(),
        };
        cmd_tool_command(Some(&path), on, &OutputFormat::Text)
            .await
            .expect("on");
        let (_, written) = load_editable_config(Some(&path)).expect("reload");
        assert_eq!(written.disabled_tools, ["Slack__post"]);
    }

    /// With `--config`, the edit lands in that file through the operator
    /// mutation, and turning the tool back on refuses while a wider pattern
    /// still covers it.
    #[tokio::test]
    async fn tool_edits_on_an_offline_config_go_through_the_mutation() {
        let config = plug_core::config::Config {
            disabled_tools: vec!["slack__*".to_string()],
            ..Default::default()
        };
        let path = config_file("offline", &config);

        cmd_tool_disable(Some(&path), vec!["github__create_issue".to_string()])
            .await
            .expect("disable");
        let (_, written) = load_editable_config(Some(&path)).expect("reload");
        assert_eq!(written.disabled_tools, ["github__create_issue", "slack__*"]);

        let error = cmd_tool_enable(Some(&path), vec!["slack__send".to_string()])
            .await
            .expect_err("a wider pattern keeps the tool off");
        assert!(error.to_string().contains("slack__*"), "{error}");
    }
}
