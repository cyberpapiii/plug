//! Every place a config refers to a server by name. Renaming a server and
//! forgetting a removed one both have to visit them, so they live together:
//! a new setting that names a server belongs in both.

use super::{Config, ServerConfig, ToolBlock};
use crate::tool_naming::{
    default_workspace_rules, format_server_prefix, group_rules, prefix_for_server,
    sanitize_tool_name, server_prefixes, without_server_name,
};
use crate::tool_patterns::{is_disabled_tool, wildcard_match};

/// The name Plug's own tools are listed under, which no server may take.
pub const RESERVED_NAME: &str = "plug";

/// What the running servers know that the config does not. Offline, nothing.
pub(crate) struct Known<'a> {
    /// The name a server reports for itself.
    pub reported: &'a dyn Fn(&str) -> Option<String>,
    /// The renamed server's tools, by the names Plug would list them under
    /// before a prefix is added.
    pub tools: Option<Vec<String>>,
}

impl Config {
    /// Give the server `old` the name `new`, here and in every reference.
    /// Returns false when there is no server `old`.
    ///
    /// A tool that was off, or kept from a client, stays so: a pattern that
    /// may also cover another server's tools is kept beside the new one.
    pub(crate) fn rename_server(&mut self, old: &str, new: &str, known: &Known<'_>) -> bool {
        let Some(server) = self.servers.remove(old) else {
            return false;
        };
        self.servers.insert(new.to_string(), server);
        let patterns = PatternRename::new(self, old, new, known);

        let mut disabled = Vec::new();
        for pattern in &self.disabled_tools {
            patterns.push_renamed(pattern, &mut disabled);
        }
        self.disabled_tools = disabled;
        let mut priority = Vec::new();
        for pattern in &self.priority_tools {
            patterns.push_renamed(pattern, &mut priority);
        }
        self.priority_tools = priority;

        let rename = |server: &mut String| {
            if server == old {
                *server = new.to_string();
            }
        };
        for settings in self.clients.values_mut() {
            settings.blocked_servers.iter_mut().for_each(rename);
            settings.blocked_servers.sort();
            settings.blocked_servers.dedup();
            settings.allowed_servers.iter_mut().for_each(rename);
            settings.allowed_servers.sort();
            settings.allowed_servers.dedup();
            for tool in &mut settings.allowed_tools {
                rename(&mut tool.server);
            }
            settings.allowed_tools.sort();
            settings.allowed_tools.dedup();

            let mut named = Vec::new();
            let mut blocks = Vec::new();
            for block in settings.blocked_tools.drain(..) {
                match block {
                    ToolBlock::Of { mut server, tool } => {
                        rename(&mut server);
                        blocks.push(ToolBlock::Of { server, tool });
                    }
                    ToolBlock::Named(pattern) => patterns.push_renamed(&pattern, &mut named),
                }
            }
            blocks.extend(named.into_iter().map(ToolBlock::Named));
            blocks.sort();
            blocks.dedup();
            settings.blocked_tools = blocks;
        }
        for watch in &mut self.events.watch {
            if watch.server == old {
                let policy = self.events.expiration.remove(&watch.event_name());
                watch.server = new.to_string();
                if let Some(policy) = policy {
                    self.events.expiration.insert(watch.event_name(), policy);
                }
            }
        }
        true
    }

    /// Remove the server `name`. Returns false when there is none.
    ///
    /// It comes off every allow list too, so a server added later under the
    /// same name is a new one and no client gets it unasked. Blocks stay:
    /// they can only keep a client from more.
    pub(crate) fn forget_server(&mut self, name: &str) -> bool {
        if self.servers.remove(name).is_none() {
            return false;
        }
        for settings in self.clients.values_mut() {
            // A list this empties still holds: nothing, not everything.
            settings.only_allowed = settings.has_allow_list();
            settings.allowed_servers.retain(|server| server != name);
            settings.allowed_tools.retain(|tool| tool.server != name);
        }
        true
    }
}

/// The prefixes of a server's tool groups, for telling what a shared one
/// becomes. A server nobody has heard from may be a Google Workspace.
fn group_prefixes(name: &str, server: &ServerConfig, reported: Option<&str>) -> Vec<String> {
    group_rules(name, server, reported)
        .or_else(|| reported.is_none().then(default_workspace_rules))
        .unwrap_or_default()
        .into_iter()
        .map(|rule| rule.prefix)
        .collect()
}

/// Moves patterns over listed tool names from one server name to another.
struct PatternRename<'a> {
    old: &'a str,
    new: &'a str,
    delimiter: String,
    /// Prefixes `old` shared with another server, and what each becomes.
    shared: Vec<(String, String)>,
    /// Prefixes tools may still be listed under once the server is renamed.
    still_plain: Vec<String>,
    still_shared: Vec<String>,
    /// Whether the server's name is left out of its tools' own names.
    drops_own_name: bool,
    tools: Option<&'a [String]>,
}

impl<'a> PatternRename<'a> {
    /// `config` already holds the server under `new`.
    fn new(config: &Config, old: &'a str, new: &'a str, known: &'a Known<'_>) -> Self {
        let server = &config.servers[new];
        let reported = (known.reported)(old);
        let reported = reported.as_deref();
        let mut shared: Vec<_> = group_prefixes(old, server, reported)
            .iter()
            .map(|group| (prefix_for_server(group, old), prefix_for_server(group, new)))
            .collect();
        shared.push((
            prefix_for_server(&format_server_prefix(old), old),
            prefix_for_server(&format_server_prefix(new), new),
        ));
        let (mut still_plain, mut still_shared) = (vec![RESERVED_NAME.to_string()], Vec::new());
        for (name, server) in &config.servers {
            let reported = (known.reported)(if name == new { old } else { name });
            let plain = server_prefixes(name, server, reported.as_deref());
            still_shared.extend(
                plain
                    .iter()
                    .chain(&group_prefixes(name, server, reported.as_deref()))
                    .map(|prefix| prefix_for_server(prefix, name)),
            );
            still_plain.extend(plain);
        }
        Self {
            old,
            new,
            delimiter: config.prefix_delimiter.clone(),
            shared,
            still_plain,
            still_shared,
            drops_own_name: group_rules(old, server, reported).is_none(),
            tools: known.tools.as_deref().filter(|tools| !tools.is_empty()),
        }
    }

    /// Add to `out` what `pattern` has to say once the server is renamed.
    fn push_renamed(&self, pattern: &str, out: &mut Vec<String>) {
        let own = format_server_prefix(self.old);
        // Written by hand with the name as the config has it.
        let by_hand = own != self.old
            && pattern
                .strip_prefix(self.old)
                .is_some_and(|rest| rest.starts_with(&self.delimiter));
        let new_own = if by_hand {
            self.new.to_string()
        } else {
            format_server_prefix(self.new)
        };
        let moves: Vec<(String, &str)> = std::iter::once((own, new_own.as_str()))
            .chain(
                self.shared
                    .iter()
                    .map(|(from, to)| (self.numbered(pattern, from), to.as_str())),
            )
            .map(|(from, to)| (format!("{from}{}", self.delimiter), to))
            .collect();

        let was_only_its = moves.iter().any(|(from, _)| {
            pattern
                .get(..from.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(from))
        }) && !self.still_covers(pattern);
        let mut entries = Vec::new();
        if !was_only_its {
            entries.push(pattern.to_string());
        }
        for (from, to) in &moves {
            for rest in remainders(pattern, from) {
                for rest in self.tool_patterns(rest) {
                    let entry = format!("{to}{}{rest}", self.delimiter);
                    if !is_disabled_tool(&entries, &entry) {
                        entries.push(entry);
                    }
                }
            }
        }
        for entry in entries {
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
    }

    /// `shared` with the number `pattern` has after it. Servers whose names
    /// read the same are told apart by one.
    fn numbered(&self, pattern: &str, shared: &str) -> String {
        let digits = pattern
            .get(..shared.len())
            .filter(|start| start.eq_ignore_ascii_case(shared))
            .map(|_| &pattern[shared.len()..])
            .and_then(|rest| rest.split_once(&self.delimiter))
            .map(|(digits, _)| digits)
            .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or_default();
        format!("{shared}{digits}")
    }

    /// Whether `pattern` may cover a tool now that the server is renamed.
    fn still_covers(&self, pattern: &str) -> bool {
        let covers =
            |prefix: &str| !remainders(pattern, &format!("{prefix}{}", self.delimiter)).is_empty();
        self.still_plain.iter().any(|prefix| covers(prefix))
            || self
                .still_shared
                .iter()
                .any(|prefix| covers(&self.numbered(pattern, prefix)))
    }

    /// What `rest`, the part of a pattern after the prefix, becomes.
    ///
    /// Plug leaves a server's name out of its tools' names: `slack_search`
    /// is listed as `Slack__search`, and as `Chat__slack_search` once the
    /// server is called `chat`. The tools say which it is. Without them,
    /// every name the tool may have is covered.
    fn tool_patterns(&self, rest: &str) -> Vec<String> {
        if !self.drops_own_name {
            return vec![rest.to_string()];
        }
        let (old, new) = (self.old, self.new);
        let is_rule = rest.contains('*');
        let own_names: Vec<String> = match self.tools {
            Some(tools) => {
                let rest = rest.to_ascii_lowercase();
                tools
                    .iter()
                    .filter(|tool| {
                        wildcard_match(&rest, &without_server_name(tool, old).to_ascii_lowercase())
                    })
                    .cloned()
                    .collect()
            }
            None if sanitize_tool_name(old) == old => vec![
                rest.to_string(),
                format!("{old}_{rest}"),
                format!("{rest}_{old}"),
                format!("{old}_{rest}_{old}"),
            ],
            None => vec![rest.to_string()],
        };
        let mut patterns = Vec::new();
        if is_rule || own_names.is_empty() {
            patterns.push(rest.to_string());
        }
        patterns.extend(
            own_names
                .iter()
                .map(|name| without_server_name(name, new).to_string()),
        );
        patterns
    }
}

/// What is left of `pattern` to match once it has matched `text`: one
/// pattern for each way it can, none when it cannot.
fn remainders<'a>(pattern: &'a str, text: &str) -> Vec<&'a str> {
    let bytes = pattern.as_bytes();
    let mut at = std::collections::BTreeSet::from([0]);
    for byte in text.bytes() {
        let mut next = std::collections::BTreeSet::new();
        for mut i in at {
            while bytes.get(i) == Some(&b'*') {
                next.insert(i);
                i += 1;
            }
            if bytes.get(i).is_some_and(|b| b.eq_ignore_ascii_case(&byte)) {
                next.insert(i + 1);
            }
        }
        at = next;
    }
    // Whatever an earlier `*` could still match, the last one reached can.
    let last_star = at.iter().rev().find(|i| bytes.get(**i) == Some(&b'*'));
    let from = last_star.copied().unwrap_or(0);
    at.range(from..)
        .map(|i| &pattern[*i..])
        .filter(|rest| !rest.is_empty())
        .collect()
}
