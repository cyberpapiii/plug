use std::path::PathBuf;

use dialoguer::console::style;
use plug_core::events::{EventStatus, WatchConfig, WatchHealth};

use crate::OutputFormat;
use crate::ui::{format_duration, print_heading, print_info_line, print_success_line};

#[derive(clap::Subcommand)]
pub(crate) enum EventCommands {
    /// Watch a tool and send an event when its result changes
    Watch {
        /// The server, by its name in `plug servers`
        server: String,
        /// The tool's own name on that server, as `plug tools <server>` lists it
        tool: String,
        /// What to call the event; it becomes `<server>.<name>` (default: the tool name)
        #[arg(long)]
        name: Option<String>,
        /// Seconds between checks (minimum 30)
        #[arg(long, default_value_t = 300)]
        every: u64,
        /// An argument for the tool, as key=value; the value may be JSON
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// Watch a tool its server does not mark read-only
        #[arg(long)]
        allow_writes: bool,
    },
    /// Set the lifetime for new subscriptions and renewals
    Expiration {
        event: String,
        /// automatic, never (on request), permanent (also when omitted), or the maximum in seconds
        setting: String,
    },
    /// Stop watching, by event name
    Unwatch {
        /// The event, as `plug events` lists it
        event: String,
    },
}

pub(crate) async fn cmd_events(
    config_path: Option<&PathBuf>,
    command: Option<EventCommands>,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    match command {
        None => cmd_event_list(config_path, output).await,
        Some(EventCommands::Watch {
            server,
            tool,
            name,
            every,
            args,
            allow_writes,
        }) => {
            let watch = WatchConfig {
                name: name.unwrap_or_else(|| event_name_from(&tool)),
                server,
                tool,
                arguments: parse_arguments(&args)?,
                every_secs: every,
                allow_writes,
            };
            cmd_event_watch(config_path, watch).await
        }
        Some(EventCommands::Expiration { event, setting }) => {
            crate::commands::apply_operator_mutation(
                config_path,
                plug_core::operator::OperatorMutation::SetEventExpiration { event, setting },
            )
            .await?;
            print_success_line("Expiration saved for new subscriptions and renewals.");
            Ok(())
        }
        Some(EventCommands::Unwatch { event }) => cmd_event_unwatch(config_path, event).await,
    }
}

/// Turn a tool name into something an event may be called.
fn event_name_from(tool: &str) -> String {
    let name: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    name.trim_matches('_').to_string()
}

/// `key=value` pairs as tool arguments. A value that parses as JSON is JSON;
/// anything else is text.
fn parse_arguments(args: &[String]) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let mut arguments = serde_json::Map::new();
    for arg in args {
        let Some((key, value)) = arg.split_once('=') else {
            anyhow::bail!("`{arg}` is not key=value");
        };
        if key.is_empty() {
            anyhow::bail!("`{arg}` has no key");
        }
        let value = serde_json::from_str(value)
            .unwrap_or_else(|_| serde_json::Value::String(value.to_string()));
        arguments.insert(key.to_string(), value);
    }
    Ok(arguments)
}

async fn cmd_event_watch(config_path: Option<&PathBuf>, watch: WatchConfig) -> anyhow::Result<()> {
    let event = watch.event_name();
    let every = watch.every_secs;
    crate::commands::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::AddWatch { watch },
    )
    .await?;
    print_success_line(format!(
        "Watching. `{event}` is sent when the result changes, checked every {}.",
        format_duration(every)
    ));
    print_info_line(style("The first result is the starting point and sends nothing.").dim());
    Ok(())
}

async fn cmd_event_unwatch(config_path: Option<&PathBuf>, event: String) -> anyhow::Result<()> {
    crate::commands::apply_operator_mutation(
        config_path,
        plug_core::operator::OperatorMutation::RemoveWatch {
            event: event.clone(),
        },
    )
    .await?;
    print_success_line(format!("Stopped watching `{event}`."));
    Ok(())
}

/// The watches and how they are doing: from the daemon when it runs and no
/// other config was named, else from the file alone. The note says why a
/// running daemon was not asked.
async fn event_statuses(
    config_path: Option<&PathBuf>,
) -> anyhow::Result<(Vec<EventStatus>, Option<String>)> {
    let mut note = None;
    if config_path.is_none() {
        match crate::ipc_client::operator(plug_core::ipc::OperatorRequest::Snapshot).await {
            Ok(plug_core::ipc::IpcResponse::OperatorSnapshot { snapshot }) => {
                return Ok((snapshot.events, None));
            }
            Err(crate::ipc_client::IpcClientError::NotRunning) => {}
            Ok(_) => note = Some("unexpected reply".to_string()),
            Err(error) => note = Some(error.without_code().to_string()),
        }
    }
    let note = note.map(|why| {
        format!("Could not read live status from Plug ({why}); showing the settings file.")
    });
    let config = plug_core::config::load_config(config_path)?;
    let statuses = EventStatus::configured(&config);
    Ok((statuses, note))
}

fn ago(timestamp: Option<u64>) -> String {
    match timestamp {
        Some(at) => format!(
            "{} ago",
            format_duration(plug_core::events::now().saturating_sub(at))
        ),
        None => "never".to_string(),
    }
}

/// One plain sentence for how a watch is doing.
pub(crate) fn health_line(status: &EventStatus) -> String {
    match status.state {
        WatchHealth::Waiting => "Waiting for the first check.".to_string(),
        WatchHealth::Watching => format!(
            "Checked {}; last change {}.",
            ago(status.last_checked),
            ago(status.last_changed)
        ),
        WatchHealth::ToolMissing => {
            "The tool is not there right now. Is the server running?".to_string()
        }
        WatchHealth::NotReadOnly => "Not watched: the tool is not marked read-only.".to_string(),
        WatchHealth::CallFailed => format!(
            "The last check failed ({}). Plug keeps trying.",
            ago(status.last_checked)
        ),
        WatchHealth::TooLarge => "The result is too large to send.".to_string(),
    }
}

async fn cmd_event_list(
    config_path: Option<&PathBuf>,
    output: &OutputFormat,
) -> anyhow::Result<()> {
    let (statuses, note) = event_statuses(config_path).await?;
    if matches!(output, OutputFormat::Json) {
        if let Some(note) = note {
            eprintln!("{note}");
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "events": statuses }))?
        );
        return Ok(());
    }
    print_heading("Events");
    if let Some(note) = note {
        crate::ui::print_warning_line(note);
    }
    if statuses.is_empty() {
        print_info_line("Nothing is watched.");
        print_info_line(style("Start with: plug events watch <server> <tool>").dim());
        return Ok(());
    }
    for status in &statuses {
        println!("  {}", style(&status.name).bold());
        if let Some(tool) = &status.tool {
            let every = status.every_secs.map(format_duration).unwrap_or_default();
            println!("    {tool} on {}, every {every}", status.server);
            println!("    {}", health_line(status));
        }
        println!("    Expiration policy: {}", status.expiration);
        if let Some(problem) = &status.problem {
            println!("    {problem}");
        } else if status.subscribers == 0 {
            println!("    No subscribers. Start a trigger in the receiving app.");
        }
        for listener in &status.listeners {
            let expires = listener.expires.map_or_else(
                || "never".into(),
                |at| {
                    format!(
                        "in {}",
                        format_duration(at.saturating_sub(plug_core::events::now()))
                    )
                },
            );
            println!(
                "    {}: expires {expires}, renewed {}, delivered {}, {} queued",
                listener.client,
                ago(listener.renewed),
                ago(listener.delivered),
                listener.queued
            );
            if let Some(request) = &listener.client_request {
                println!(
                    "    Client requested: {request}. In-place renewals: {}",
                    listener.renewals
                );
            }
            if let Some(problem) = &listener.failure {
                println!("    {problem}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_take_json_values_and_fall_back_to_text() {
        let arguments = parse_arguments(&[
            "query=is:unread".to_string(),
            "limit=5".to_string(),
            "labels=[\"a\"]".to_string(),
        ])
        .unwrap();
        assert_eq!(arguments["query"], "is:unread");
        assert_eq!(arguments["limit"], 5);
        assert_eq!(arguments["labels"], serde_json::json!(["a"]));
        assert!(parse_arguments(&["novalue".to_string()]).is_err());
    }

    #[test]
    fn an_event_is_named_after_its_tool_unless_told_otherwise() {
        assert_eq!(event_name_from("Search-Messages"), "search_messages");
        assert_eq!(event_name_from("__list__"), "list");
    }

    #[test]
    fn a_watch_says_how_it_is_doing_in_plain_words() {
        let mut status = EventStatus::waiting(&WatchConfig {
            name: "inbox".into(),
            server: "mail".into(),
            tool: "unread".into(),
            arguments: Default::default(),
            every_secs: 60,
            allow_writes: false,
        });
        assert_eq!(health_line(&status), "Waiting for the first check.");
        status.state = WatchHealth::Watching;
        status.last_checked = Some(plug_core::events::now());
        assert!(health_line(&status).ends_with("last change never."));
    }
}
