//! Every place a config refers to a server by name. Renaming a server and
//! forgetting a removed one both have to visit them, so they live together:
//! a new setting that names a server belongs in both.

use super::Live;
use crate::config::{Config, RESERVED_NAME, ServerConfig, ToolBlock};
use crate::tool_naming::{
    default_workspace_rules, format_server_prefix, group_rules, prefix_for_server,
    sanitize_tool_name, server_prefixes, without_server_name,
};
use crate::tool_patterns::{is_disabled_tool, wildcard_match};

impl Config {
    /// Give the server `old` the name `new`, here and in every reference.
    /// Returns false when there is no server `old`.
    ///
    /// A tool that was off, or kept from a client, stays so: a pattern that
    /// may also cover another server's tools is kept beside the new one.
    pub(crate) fn rename_server(&mut self, old: &str, new: &str, live: &dyn Live) -> bool {
        let Some(server) = self.servers.remove(old) else {
            return false;
        };
        self.servers.insert(new.to_string(), server);
        let patterns = PatternRename::new(self, old, new, live);

        self.disabled_tools = patterns.renamed(&self.disabled_tools);
        self.priority_tools = patterns.renamed(&self.priority_tools);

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
                    ToolBlock::Named(pattern) => named.push(pattern),
                }
            }
            blocks.extend(patterns.renamed(&named).into_iter().map(ToolBlock::Named));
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

/// Whether `prefix` is `shared`, or `shared` with the number that tells apart
/// servers whose names read the same.
fn is_shared(prefix: &str, shared: &str) -> bool {
    prefix
        .split_at_checked(shared.len())
        .is_some_and(|(start, number)| {
            start.eq_ignore_ascii_case(shared) && number.bytes().all(|b| b.is_ascii_digit())
        })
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
    tools: Option<Vec<String>>,
}

impl<'a> PatternRename<'a> {
    /// `config` already holds the server under `new`.
    fn new(config: &Config, old: &'a str, new: &'a str, live: &dyn Live) -> Self {
        let server = &config.servers[new];
        let reported = live.reported_name(old);
        let reported = reported.as_deref();
        let (mut still_plain, mut still_shared) = (vec![RESERVED_NAME.to_string()], Vec::new());
        for (name, server) in &config.servers {
            let reported = live.reported_name(if name == new { old } else { name });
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
            shared: group_prefixes(old, server, reported)
                .into_iter()
                .map(|group| (group.clone(), group))
                .chain([(format_server_prefix(old), format_server_prefix(new))])
                .map(|(from, to)| (prefix_for_server(&from, old), prefix_for_server(&to, new)))
                .collect(),
            still_plain,
            still_shared,
            drops_own_name: group_rules(old, server, reported).is_none(),
            tools: live.tools_of(old).filter(|tools| !tools.is_empty()),
        }
    }

    /// What `patterns` have to say once the server is renamed.
    fn renamed(&self, patterns: &[String]) -> Vec<String> {
        let mut renamed = Vec::new();
        for entry in patterns.iter().flat_map(|pattern| self.entries(pattern)) {
            if !renamed.contains(&entry) {
                renamed.push(entry);
            }
        }
        renamed
    }

    fn entries(&self, pattern: &str) -> Vec<String> {
        let own = format_server_prefix(self.old);
        // One written by hand may have the name as the config has it.
        let by_hand = own != self.old && pattern.starts_with(self.old);
        let new_own = if by_hand {
            self.new.to_string()
        } else {
            format_server_prefix(self.new)
        };
        // Empty for a pattern that may cover more than one prefix.
        let prefix = pattern
            .split_once(&self.delimiter)
            .map(|(prefix, _)| prefix)
            .filter(|prefix| !prefix.contains('*'))
            .unwrap_or_default();
        let mut moves = vec![(own.as_str(), new_own.as_str())];
        moves.extend(self.shared.iter().map(|(from, to)| {
            let from = if is_shared(prefix, from) {
                prefix
            } else {
                from
            };
            (from, to.as_str())
        }));

        let only_its = moves
            .iter()
            .any(|(from, _)| from.eq_ignore_ascii_case(prefix))
            && !self
                .still_plain
                .iter()
                .any(|still| still.eq_ignore_ascii_case(prefix))
            && !self
                .still_shared
                .iter()
                .any(|still| is_shared(prefix, still));
        let mut entries = Vec::new();
        if !only_its {
            entries.push(pattern.to_string());
        }
        for (from, to) in moves {
            for rest in remainders(pattern, &format!("{from}{}", self.delimiter)) {
                for rest in self.tool_patterns(rest) {
                    let entry = format!("{to}{}{rest}", self.delimiter);
                    if !is_disabled_tool(&entries, &entry) {
                        entries.push(entry);
                    }
                }
            }
        }
        entries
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
        let own_names: Vec<String> = match &self.tools {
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

/// What is left of `pattern` to match once it has matched `text`: one pattern
/// for each way it can, none when it cannot.
fn remainders<'a>(pattern: &'a str, text: &str) -> Vec<&'a str> {
    let text = text.to_ascii_lowercase();
    let mut found = Vec::new();
    for (at, c) in pattern.char_indices().rev() {
        let end = at + c.len_utf8();
        if !wildcard_match(&pattern[..end].to_ascii_lowercase(), &text) {
            continue;
        }
        if c == '*' {
            // It may match more than `text`, and so all an earlier one could.
            found.push(&pattern[at..]);
            break;
        }
        if end < pattern.len() {
            found.push(&pattern[end..]);
        }
    }
    found.reverse();
    found
}
