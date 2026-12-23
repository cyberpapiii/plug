//! Plug's links in the settings files of AI clients: reading, writing,
//! judging and repairing them.

use std::path::{Path, PathBuf};

use plug_core::clients::{ClientTarget, ConnectArgs, LinkTransport, Scope, ServerEntry};
use plug_core::config::HttpConfig;

/// What a Plug entry in a client's file runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlugLinkDisposition {
    Canonical,
    RecognizedLegacy,
    UnknownCommand,
    Http,
    Missing,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ClientRepairItem {
    pub target: String,
    pub path: PathBuf,
    pub disposition: PlugLinkDisposition,
    pub changed: bool,
    pub message: String,
}

impl ClientRepairItem {
    /// A stdio link that does not run the canonical command and was not
    /// changed to.
    pub fn needs_repair(&self) -> bool {
        !self.changed
            && matches!(
                self.disposition,
                PlugLinkDisposition::RecognizedLegacy | PlugLinkDisposition::UnknownCommand
            )
    }
}

pub(crate) fn repair_needed(items: &[ClientRepairItem]) -> bool {
    items.iter().any(ClientRepairItem::needs_repair)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ClientRepairReport {
    pub canonical_command: PathBuf,
    pub items: Vec<ClientRepairItem>,
    /// A link still needs repair: one that does not run the canonical
    /// command and was not changed. The app reads this rather than judging
    /// the dispositions itself.
    pub repair_needed: bool,
}

impl ClientRepairReport {
    pub fn new(canonical_command: PathBuf, items: Vec<ClientRepairItem>) -> Self {
        let repair_needed = repair_needed(&items);
        Self {
            canonical_command,
            items,
            repair_needed,
        }
    }
}

/// What `plug link` and `plug unlink` did to one client's settings file.
#[derive(Debug, serde::Serialize)]
pub(crate) struct LinkChange {
    pub(crate) target: &'static str,
    pub(crate) name: &'static str,
    pub(crate) path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) transport: Option<LinkTransport>,
}

/// Plug's entry in `target`'s user settings file, if it has one.
pub(crate) fn linked(target: ClientTarget, plug: &HttpConfig) -> Option<ServerEntry> {
    let path = target.config_path(Scope::User)?;
    let content = std::fs::read_to_string(path).ok()?;
    target.layout().read_plug(&content, plug)
}

pub(crate) fn link_transport(entry: &ServerEntry) -> LinkTransport {
    if entry.url.is_some() {
        LinkTransport::Http
    } else {
        LinkTransport::Stdio
    }
}

/// The listed clients that have a link to Plug, each with its link.
pub(crate) fn linked_clients(plug: &HttpConfig) -> Vec<(ClientTarget, ServerEntry)> {
    ClientTarget::listed()
        .filter_map(|target| Some((target, linked(target, plug)?)))
        .collect()
}

/// Write `edit` of the file's contents back, whole or not at all. A missing
/// file is empty.
pub(crate) fn edit_file(
    path: &Path,
    edit: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    plug_core::fs_perm::write_atomic_keeping_mode(path, edit(&existing)?.as_bytes())?;
    Ok(())
}

pub(crate) fn write_link(
    target: ClientTarget,
    transport: LinkTransport,
    plug: &HttpConfig,
    servers: &[String],
) -> anyhow::Result<LinkChange> {
    let command = match transport {
        LinkTransport::Stdio => crate::install::canonical_client_command()?
            .to_string_lossy()
            .into_owned(),
        LinkTransport::Http => String::new(),
    };
    let entry = target.plug_entry(transport, &command, &plug.mcp_url());
    let path = target
        .config_path(Scope::User)
        .ok_or_else(|| anyhow::anyhow!("cannot find your home folder"))?;
    edit_file(&path, |existing| {
        if servers.is_empty() {
            return target.layout().link(existing, &entry, plug);
        }
        use plug_core::clients::PlugLink;
        let mut entries = Vec::new();
        for server in servers {
            let segment = plug_core::config::server_segment(server)
                .ok_or_else(|| anyhow::anyhow!("invalid server name"))?;
            let url = format!("{}/{segment}", plug.mcp_url().trim_end_matches('/'));
            let args = target.connect_args(Some(server));
            let link = match transport {
                LinkTransport::Stdio => PlugLink::Stdio {
                    command: &command,
                    args: &args,
                },
                LinkTransport::Http => PlugLink::Http { url: &url },
            };
            entries.push((server.clone(), target.layout().entry(&link)));
        }
        target.layout().link_servers(existing, &entries, plug)
    })?;
    Ok(LinkChange {
        target: target.slug(),
        name: target.display_name(),
        path,
        transport: Some(transport),
    })
}

/// Take Plug out of `target`'s settings file. `None` when there is no file.
pub(crate) fn remove_link(
    target: ClientTarget,
    plug: &HttpConfig,
) -> anyhow::Result<Option<LinkChange>> {
    let Some(path) = target.config_path(Scope::User) else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    edit_file(&path, |existing| target.layout().unlink(existing, plug))?;
    Ok(Some(LinkChange {
        target: target.slug(),
        name: target.display_name(),
        path,
        transport: None,
    }))
}

/// Classify a stdio `plug` entry without executing its configured command.
///
/// Repair is intentionally limited to paths that can only reasonably be a
/// Plug installation. A bare `plug` command or an arbitrary executable might
/// be another program, so it remains untouched.
pub fn classify_plug_client_command(
    command: &str,
    args: &[String],
    canonical: &Path,
) -> PlugLinkDisposition {
    if ConnectArgs::parse(args).is_none() {
        return PlugLinkDisposition::UnknownCommand;
    }

    let command_path = Path::new(command);
    if crate::process_util::paths_match(command_path, canonical) {
        return PlugLinkDisposition::Canonical;
    }

    let identified_path = command_path
        .canonicalize()
        .unwrap_or_else(|_| command_path.into());
    if is_recognized_legacy_plug_path(&identified_path) {
        PlugLinkDisposition::RecognizedLegacy
    } else {
        PlugLinkDisposition::UnknownCommand
    }
}

fn is_recognized_legacy_plug_path(path: &Path) -> bool {
    if crate::legacy_programs::is_recognized_legacy_program(path) {
        return true;
    }

    let path_components = path.components().collect::<Vec<_>>();
    let has_suffix = |suffix: &[&str]| {
        path_components.len() >= suffix.len()
            && path_components[path_components.len() - suffix.len()..]
                .iter()
                .map(|component| component.as_os_str())
                .eq(suffix.iter().map(std::ffi::OsStr::new))
    };

    // A client may also run the app's binary or a development build directly.
    crate::install::is_app_executable(path)
        || has_suffix(&["target", "debug", "plug"])
        || has_suffix(&["target", "release", "plug"])
}

/// What each of Plug's entries in `content` runs, and `content` with every
/// recognized older Plug pointed at `canonical`, when it has one.
pub(crate) fn repair_content(
    target: ClientTarget,
    content: &str,
    canonical: &Path,
    own: &HttpConfig,
) -> anyhow::Result<(Vec<PlugLinkDisposition>, Option<String>)> {
    let layout = target.layout();
    let mut dispositions = Vec::new();
    let mut updated = None;
    for (name, entry) in layout.plug_entries(content, own) {
        let Some(entry) = entry else { continue };
        let disposition = match (entry.command.as_deref(), entry.args.as_deref()) {
            _ if entry.url.is_some() => PlugLinkDisposition::Http,
            (Some(command), Some(args)) => classify_plug_client_command(command, args, canonical),
            _ => PlugLinkDisposition::UnknownCommand,
        };
        if disposition == PlugLinkDisposition::RecognizedLegacy {
            let server = entry
                .args
                .as_deref()
                .and_then(|args| ConnectArgs::parse(args)?.server);
            updated = Some(layout.set_plug_command(
                updated.as_deref().unwrap_or(content),
                &name,
                &canonical.to_string_lossy(),
                &target.connect_args(server),
            )?);
        }
        if !dispositions.contains(&disposition) {
            dispositions.push(disposition);
        }
    }
    if dispositions.is_empty() {
        dispositions.push(PlugLinkDisposition::Missing);
    }
    Ok((dispositions, updated))
}

/// Inspect `target`'s links against `canonical`, and repair them when
/// `write`. One item for each kind of link the file has, and none when the
/// client has no settings file.
pub(crate) fn inspect_link(
    target: ClientTarget,
    canonical: &Path,
    write: bool,
    plug: &HttpConfig,
) -> Vec<ClientRepairItem> {
    let Some(path) = target.config_path(Scope::User) else {
        return Vec::new();
    };
    let item = |disposition, changed, message: String| ClientRepairItem {
        target: target.slug().to_string(),
        path: path.clone(),
        disposition,
        changed,
        message,
    };
    let unreadable =
        |message: String| vec![item(PlugLinkDisposition::UnknownCommand, false, message)];
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            return unreadable(format!(
                "Could not read client config; left unchanged: {error}"
            ));
        }
    };
    let (dispositions, updated) = match repair_content(target, &content, canonical, plug) {
        Ok(repair) => repair,
        Err(error) => {
            return unreadable(format!(
                "Could not inspect client config; left unchanged: {error}"
            ));
        }
    };
    let (changed, legacy_message) = match updated {
        Some(updated) if write => {
            match plug_core::fs_perm::write_atomic_keeping_mode(&path, updated.as_bytes()) {
                Ok(()) => (
                    true,
                    "Repaired a recognized legacy Plug command.".to_string(),
                ),
                Err(error) => (
                    false,
                    format!("Could not repair recognized Plug command: {error}"),
                ),
            }
        }
        _ => (
            false,
            "Recognized legacy Plug command needs repair.".to_string(),
        ),
    };
    dispositions
        .into_iter()
        .map(|disposition| {
            let message = match disposition {
                PlugLinkDisposition::RecognizedLegacy => {
                    return item(disposition, changed, legacy_message.clone());
                }
                PlugLinkDisposition::Canonical => "Already uses the canonical Plug command.",
                PlugLinkDisposition::UnknownCommand => {
                    "Plug command is not recognized; left unchanged."
                }
                PlugLinkDisposition::Http => "HTTP Plug entry does not need a command repair.",
                PlugLinkDisposition::Missing => "No Plug entry found; left unchanged.",
            };
            item(disposition, false, message.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_content_preserves_canonical_and_unknown_json_entries() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let canonical_content = format!(
            r#"{{"mcpServers":{{"plug":{{"command":"{}","args":["connect"],"custom":true}},"other":{{"command":"other"}}}},"unknown":{{"preserved":true}}}}"#,
            canonical.display()
        );
        let canonical_repair = repair_content(
            ClientTarget::Cursor,
            &canonical_content,
            canonical,
            &Default::default(),
        )
        .expect("canonical config should parse");
        assert_eq!(canonical_repair.0, [PlugLinkDisposition::Canonical]);
        assert_eq!(canonical_repair.1, None);

        let unknown_content = r#"{"mcpServers":{"plug":{"command":"/tmp/other","args":["connect"]},"other":{"command":"other"}},"unknown":{"preserved":true}}"#;
        let unknown_repair = repair_content(
            ClientTarget::Cursor,
            unknown_content,
            canonical,
            &Default::default(),
        )
        .expect("unknown config should parse");
        assert_eq!(unknown_repair.0, [PlugLinkDisposition::UnknownCommand]);
        assert_eq!(unknown_repair.1, None);
    }

    #[test]
    fn repair_content_updates_legacy_json_toml_and_yaml_without_losing_neighbors() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let cargo_command = dirs::home_dir()
            .expect("test home directory")
            .join(".cargo/bin/plug")
            .to_string_lossy()
            .into_owned();
        let fixtures = vec![
            (
                ClientTarget::Cursor,
                format!(r#"{{"mcpServers":{{"plug":{{"command":"{cargo_command}","args":["connect"]}},"other":{{"command":"other"}}}},"unknown":{{"preserved":true}}}}"#),
            ),
            (
                ClientTarget::CodexCli,
                "[mcp_servers.plug]\ncommand = \"/opt/homebrew/bin/plug\"\nargs = [\"connect\"]\nunknown = \"keep\"\n\n[mcp_servers.other]\ncommand = \"other\"\n".to_string(),
            ),
            (
                ClientTarget::Goose,
                "extensions:\n  plug:\n    type: stdio\n    command: /Users/rob/src/plug/target/release/plug\n    args: [connect]\n    unknown: keep\n  other:\n    type: stdio\n    command: other\nunknown: preserved\n".to_string(),
            ),
        ];

        for (target, content) in &fixtures {
            let repair = repair_content(*target, content, canonical, &Default::default())
                .expect("legacy config should parse");
            assert_eq!(repair.0, [PlugLinkDisposition::RecognizedLegacy]);
            let updated = repair.1.expect("legacy entry should update");
            assert!(updated.contains(canonical.to_str().unwrap()));
            assert!(updated.contains("other"));
            assert!(updated.contains("unknown"));
        }
    }

    #[test]
    fn repair_rejects_invalid_args_and_updates_the_same_json_container_it_parsed() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let cargo_command = dirs::home_dir()
            .expect("test home directory")
            .join(".cargo/bin/plug")
            .to_string_lossy()
            .into_owned();
        let invalid_args = format!(
            r#"{{"mcpServers":{{"plug":{{"command":"{cargo_command}","args":["connect",7]}}}}}}"#
        );
        let valid_args = format!(
            r#"{{"mcpServers":{{"plug":{{"command":"{cargo_command}","args":["connect"]}}}}}}"#
        );
        let recognized = repair_content(
            ClientTarget::Cursor,
            &valid_args,
            canonical,
            &Default::default(),
        )
        .expect("recognized Cargo path should be repairable with valid args");
        assert_eq!(recognized.0, [PlugLinkDisposition::RecognizedLegacy]);
        let invalid = repair_content(
            ClientTarget::Cursor,
            &invalid_args,
            canonical,
            &Default::default(),
        )
        .expect("invalid args are reported, not repaired");
        assert_eq!(invalid.0, [PlugLinkDisposition::UnknownCommand]);
        assert_eq!(invalid.1, None);

        let dual_container = format!(
            r#"{{"mcpServers":{{"other":{{"command":"other"}}}},"context_servers":{{"plug":{{"command":"{cargo_command}","args":["connect"]}}}}}}"#
        );
        let repaired = repair_content(
            ClientTarget::Zed,
            &dual_container,
            canonical,
            &Default::default(),
        )
        .expect("dual container config should repair");
        let updated = repaired
            .1
            .expect("context_servers Plug entry should update");
        let json: serde_json::Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(
            json["context_servers"]["plug"]["command"].as_str(),
            canonical.to_str()
        );
        assert_eq!(
            json["mcpServers"]["other"]["command"].as_str(),
            Some("other")
        );
    }

    #[test]
    fn repair_preserves_toml_and_yaml_comments_outside_repaired_fields() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let cargo_command = dirs::home_dir()
            .expect("test home directory")
            .join(".cargo/bin/plug")
            .to_string_lossy()
            .into_owned();
        let fixtures = vec![
            (
                ClientTarget::CodexCli,
                "# keep this document comment\n[mcp_servers.plug]\n# keep this entry comment\ncommand = \"/opt/homebrew/bin/plug\" # command note\nargs = [\"connect\"] # args note\nunknown = \"keep\"\n\n# keep neighboring comment\n[mcp_servers.other]\ncommand = \"other\"\n".to_string(),
                "# keep neighboring comment",
            ),
            (
                ClientTarget::Goose,
                format!("# keep this document comment\nextensions:\n  plug:\n    # keep this entry comment\n    command: {cargo_command} # command note\n    args: [connect] # args note\n    unknown: keep\n  # keep neighboring comment\n  other:\n    command: other\n"),
                "# keep neighboring comment",
            ),
        ];
        for (target, content, retained_comment) in fixtures {
            let repair = repair_content(target, &content, canonical, &Default::default()).unwrap();
            let updated = repair.1.expect("legacy entry should update");
            assert!(updated.contains("# keep this document comment"));
            assert!(updated.contains(retained_comment));
            assert!(updated.contains("# command note"));
            assert!(updated.contains("# args note"));
            assert!(updated.contains("unknown = \"keep\"") || updated.contains("unknown: keep"));
        }
    }

    #[test]
    fn repair_replaces_complete_multiline_toml_and_yaml_args_values() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let cargo_command = dirs::home_dir()
            .expect("test home directory")
            .join(".cargo/bin/plug")
            .to_string_lossy()
            .into_owned();
        let fixtures = vec![
            (
                ClientTarget::CodexCli,
                "[mcp_servers.plug]\ncommand = \"/opt/homebrew/bin/plug\"\nargs = [\n  \"connect\",\n]\n\n# retain this unrelated comment\n[mcp_servers.other]\ncommand = \"other\"\n".to_string(),
            ),
            (
                ClientTarget::Goose,
                format!("extensions:\n  plug:\n    command: {cargo_command}\n    args:\n\n      - connect\n\n  # retain this unrelated comment\n  other:\n    command: other\n"),
            ),
        ];
        for (target, content) in fixtures {
            let repair = repair_content(target, &content, canonical, &Default::default()).unwrap();
            let updated = repair.1.expect("legacy entry should update");
            assert!(updated.contains("# retain this unrelated comment"));
            assert!(
                updated.contains("[mcp_servers.other]\ncommand = \"other\"")
                    || updated.contains("other:\n    command: other")
            );
            match target {
                ClientTarget::CodexCli => {
                    assert!(toml::from_str::<toml::Value>(&updated).is_ok());
                }
                ClientTarget::Goose => {
                    assert!(serde_norway::from_str::<serde_norway::Value>(&updated).is_ok());
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn classifies_only_canonical_or_recognized_legacy_connect_commands() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let connect = vec!["connect".to_string()];
        let home = dirs::home_dir().expect("test home directory");

        assert_eq!(
            classify_plug_client_command(canonical.to_str().unwrap(), &connect, canonical),
            PlugLinkDisposition::Canonical
        );
        for legacy in [
            home.join(".cargo/bin/plug").to_string_lossy().into_owned(),
            "/opt/homebrew/bin/plug".to_string(),
            home.join("Applications/Plug.app/Contents/Resources/plug")
                .to_string_lossy()
                .into_owned(),
            "/Users/rob/src/plug/target/release/plug".to_string(),
        ] {
            assert_eq!(
                classify_plug_client_command(&legacy, &connect, canonical),
                PlugLinkDisposition::RecognizedLegacy,
                "{legacy} should be a recognized legacy Plug command"
            );
        }
        assert_eq!(
            classify_plug_client_command("/usr/local/bin/not-plug", &connect, canonical),
            PlugLinkDisposition::UnknownCommand
        );
        assert_eq!(
            classify_plug_client_command(
                "/Users/rob/project/target/release/plug",
                &["serve".to_string()],
                canonical,
            ),
            PlugLinkDisposition::UnknownCommand
        );

        // A link that says which client it serves is the same link.
        let named = ["connect", "--client", "cursor"].map(str::to_string);
        assert_eq!(
            classify_plug_client_command(canonical.to_str().unwrap(), &named, canonical),
            PlugLinkDisposition::Canonical
        );
        assert_eq!(
            classify_plug_client_command("/opt/homebrew/bin/plug", &named, canonical),
            PlugLinkDisposition::RecognizedLegacy
        );
        for other in [
            vec!["connect", "--client"],
            vec!["connect", "--config", "/tmp/other.toml"],
            vec!["connect", "--client", "cursor", "--verbose"],
        ] {
            let other: Vec<String> = other.into_iter().map(str::to_string).collect();
            assert_eq!(
                classify_plug_client_command(canonical.to_str().unwrap(), &other, canonical),
                PlugLinkDisposition::UnknownCommand,
                "{other:?} is not an argument list plug link writes"
            );
        }
    }

    #[test]
    fn rejects_broad_legacy_path_shapes() {
        let canonical = std::path::Path::new("/Applications/Plug.app/Contents/Resources/plug");
        let connect = vec!["connect".to_string()];
        for command in [
            "/tmp/homebrew/bin/plug",
            "/tmp/opt/homebrew/bin/plug",
            "/tmp/usr/local/bin/plug",
            "/Applications/Other Plug.app/Contents/Resources/plug",
            "/Users/rob/project/target/custom/plug",
            "/Users/rob/target/release/plug/not-a-plug/plug",
        ] {
            assert_eq!(
                classify_plug_client_command(command, &connect, canonical),
                PlugLinkDisposition::UnknownCommand,
                "{command} must not be adopted"
            );
        }
    }

    #[test]
    fn every_per_server_link_in_a_file_is_repaired() {
        let canonical = Path::new("/Applications/Plug.app/Contents/Resources/plug");
        for target in [
            ClientTarget::Cursor,
            ClientTarget::CodexCli,
            ClientTarget::Hermes,
        ] {
            let layout = target.layout();
            let entry = |command: &str, server: &str| {
                let args = target.connect_args(Some(server));
                let link = plug_core::clients::PlugLink::Stdio {
                    command,
                    args: &args,
                };
                (server.to_string(), layout.entry(&link))
            };
            let own = HttpConfig::default();
            let content = layout
                .link_servers(
                    "",
                    &[
                        entry(canonical.to_str().unwrap(), "docs"),
                        entry("/opt/homebrew/bin/plug", "mail"),
                        entry("/opt/homebrew/bin/plug", "slack"),
                    ],
                    &own,
                )
                .unwrap();
            let (dispositions, updated) =
                repair_content(target, &content, canonical, &own).unwrap();
            assert_eq!(
                dispositions,
                [
                    PlugLinkDisposition::Canonical,
                    PlugLinkDisposition::RecognizedLegacy
                ],
                "{target:?}"
            );
            let updated = updated.expect("the older links are repaired");
            assert!(!updated.contains("homebrew"), "{updated}");
            assert_eq!(
                layout.selected_servers(&updated, &own),
                ["docs", "mail", "slack"],
                "{updated}"
            );
            assert_eq!(
                repair_content(target, &updated, canonical, &own).unwrap(),
                (vec![PlugLinkDisposition::Canonical], None)
            );
        }
    }
}
