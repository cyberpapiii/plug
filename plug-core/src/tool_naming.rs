/// The server id Plug's own tools (`plug__search_tools` and the other meta
/// tools) are routed under. No configured server can have it.
pub const INTERNAL_SERVER_ID: &str = "__plug_internal__";

/// A tool as its server knows it, whatever name Plug lists it under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerTool {
    pub server: String,
    /// The server's own name for the tool.
    pub tool: String,
}

impl ServerTool {
    pub fn new(server: impl Into<String>, tool: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            tool: tool.into(),
        }
    }
}

/// Where a kept result came from: the name its tool was called by, and the
/// tool itself when Plug knew it. Who may read the result back follows the
/// tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSource {
    pub listed: String,
    pub behind: Option<ServerTool>,
}

#[cfg(test)]
impl ToolSource {
    pub(crate) fn unknown(listed: &str) -> Self {
        Self {
            listed: listed.to_string(),
            behind: None,
        }
    }

    pub(crate) fn of(listed: &str, server: &str, tool: &str) -> Self {
        Self {
            listed: listed.to_string(),
            behind: Some(ServerTool::new(server, tool)),
        }
    }
}

/// Sanitize a tool name into snake_case for LLM API compatibility.
///
/// Handles hyphens, dots, camelCase, PascalCase, and acronyms.
/// Examples:
/// - `"create-comment"` → `"create_comment"`
/// - `"listProjects"` → `"list_projects"`
/// - `"getHTTPResponse"` → `"get_http_response"`
/// - `"admin.tools.list"` → `"admin_tools_list"`
pub fn sanitize_tool_name(name: &str) -> String {
    let mut result = String::with_capacity(name.len() + 4);

    // Replace hyphens and dots with underscores, then handle camelCase
    let chars: Vec<char> = name.chars().collect();

    for i in 0..chars.len() {
        let c = chars[i];

        if c == '-' || c == '.' {
            result.push('_');
            continue;
        }

        if c.is_uppercase() {
            // Insert underscore before uppercase if:
            // 1. Not at the start
            // 2. Previous char is lowercase or digit, OR
            // 3. Previous char is uppercase and next char is lowercase (end of acronym)
            if i > 0 {
                let prev = chars[i - 1];
                let next = chars.get(i + 1);

                if prev.is_lowercase() || prev.is_ascii_digit() {
                    result.push('_');
                } else if prev.is_uppercase()
                    && let Some(&n) = next
                    && n.is_lowercase()
                {
                    result.push('_');
                }
            }
            result.push(c.to_ascii_lowercase());
        } else {
            result.push(c);
        }
    }

    // Collapse multiple underscores and trim leading/trailing
    let mut collapsed = String::with_capacity(result.len());
    let mut prev_underscore = true; // treat start as underscore to trim leading
    for c in result.chars() {
        if c == '_' {
            if !prev_underscore {
                collapsed.push('_');
            }
            prev_underscore = true;
        } else {
            collapsed.push(c);
            prev_underscore = false;
        }
    }

    if collapsed.ends_with('_') {
        collapsed.pop();
    }

    collapsed
}

/// Capitalize the first letter of a server name for use as a wire name prefix.
/// "slack" -> "Slack", "imessage" -> "IMessage", "context7" -> "Context7"
pub fn format_server_prefix(server_name: &str) -> String {
    match server_name.to_ascii_lowercase().as_str() {
        "github" => return "GitHub".to_string(),
        "imessage" => return "IMessage".to_string(),
        _ => {}
    }

    let mut chars = server_name.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut result = first.to_uppercase().to_string();
            result.extend(chars);
            result
        }
    }
}

/// `tool` with its server's name left off either end, which the prefix
/// already says: `slack_search` on `slack` is `search`.
pub fn without_server_name<'a>(tool: &'a str, server_name: &str) -> &'a str {
    let tool = tool
        .strip_prefix(server_name)
        .and_then(|rest| rest.strip_prefix(['_', '-']))
        .unwrap_or(tool);
    tool.strip_suffix(server_name)
        .and_then(|rest| rest.strip_suffix(['_', '-']))
        .unwrap_or(tool)
}

/// Generate a human-readable title from a server prefix and tool name.
/// ("Slack", "search_messages") -> "Slack: Search Messages"
/// ("Gmail", "get_messages_content_batch") -> "Gmail: Get Messages Content Batch"
pub fn generate_title(server_prefix: &str, tool_name: &str) -> String {
    let words: Vec<String> = tool_name
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut result = first.to_uppercase().to_string();
                    result.extend(chars);
                    result
                }
            }
        })
        .collect();
    format!("{}: {}", server_prefix, words.join(" "))
}

/// Build the wire name: "{ServerPrefix}{delimiter}{tool_name}"
/// ("Slack", "search_messages", "__") -> "Slack__search_messages"
pub fn build_wire_name(server_prefix: &str, tool_name: &str, delimiter: &str) -> String {
    format!("{}{}{}", server_prefix, delimiter, tool_name)
}

/// Result of classifying a tool with rules.
struct ClassifyResult {
    /// The group prefix (e.g. "Gmail", "GoogleDrive").
    prefix: String,
    /// The original tool name (unmodified).
    name: String,
    /// Keywords to strip from the name to avoid redundancy.
    strip_keywords: Vec<String>,
}

/// Classify a tool by the first of `rules` it matches.
fn classify_with_rules(
    tool_name: &str,
    rules: &[crate::config::ToolGroupRule],
) -> Option<ClassifyResult> {
    for rule in rules {
        if rule
            .contains
            .iter()
            .any(|kw| tool_name.contains(kw.as_str()))
        {
            return Some(ClassifyResult {
                prefix: rule.prefix.clone(),
                name: tool_name.to_string(),
                strip_keywords: rule.strip.clone(),
            });
        }
    }
    None
}

/// Strip multiple keywords from a tool name, applying each in order.
fn strip_keywords(tool_name: &str, keywords: &[String]) -> String {
    let mut result = tool_name.to_string();
    for kw in keywords {
        let stripped = strip_keyword(&result, kw);
        if stripped != result {
            result = stripped;
            break; // Only strip one keyword to avoid over-stripping
        }
    }
    result
}

/// Strip a matched keyword from a tool name at word boundaries (underscore-delimited).
/// Returns the stripped name, or the original if stripping would produce an empty string.
///
/// The keyword must appear as a complete word segment bounded by underscores or
/// string boundaries. This prevents partial matches (e.g. "sheet" inside "spreadsheets").
///
/// Examples:
/// - ("get_gmail_message_content", "gmail") -> "get_message_content"
/// - ("search_drive_files", "drive") -> "search_files"
/// - ("create_sheet", "sheet") -> "create"
/// - ("get_page", "get_page") -> "get_page" (full match, keep original)
/// - ("list_spreadsheets", "spreadsheet") -> "list_spreadsheets" (no word boundary match)
fn strip_keyword(tool_name: &str, keyword: &str) -> String {
    // Don't strip if the keyword IS the entire name
    if tool_name == keyword {
        return tool_name.to_string();
    }

    // Split into underscore-delimited words, filtering out empty segments
    // (handles keywords like "doc_" or "_doc" that have leading/trailing underscores)
    let words: Vec<&str> = tool_name.split('_').filter(|w| !w.is_empty()).collect();
    let kw_words: Vec<&str> = keyword.split('_').filter(|w| !w.is_empty()).collect();
    let kw_len = kw_words.len();

    if words.len() >= kw_len {
        for start in 0..=(words.len() - kw_len) {
            if words[start..start + kw_len] == kw_words[..] {
                let mut remaining: Vec<&str> = Vec::new();
                remaining.extend_from_slice(&words[..start]);
                remaining.extend_from_slice(&words[start + kw_len..]);
                let result = remaining.join("_");
                if result.is_empty() {
                    return tool_name.to_string();
                }
                return result;
            }
        }
    }

    // No word-boundary match found — return original
    tool_name.to_string()
}

/// Returns the built-in tool group rules for the Google Workspace MCP server.
/// Used as defaults when no `tool_groups` config is specified for the `workspace` server.
pub(crate) fn default_workspace_rules() -> Vec<crate::config::ToolGroupRule> {
    use crate::config::ToolGroupRule;
    vec![
        ToolGroupRule {
            prefix: "Gmail".into(),
            contains: vec!["gmail".into()],
            strip: vec!["gmail".into()],
        },
        ToolGroupRule {
            prefix: "GoogleDrive".into(),
            contains: vec!["drive".into()],
            strip: vec!["drive".into()],
        },
        ToolGroupRule {
            prefix: "GoogleSheets".into(),
            contains: vec![
                "spreadsheet".into(),
                "sheet".into(),
                "conditional_formatting".into(),
            ],
            strip: vec!["spreadsheet".into(), "sheet".into()],
        },
        ToolGroupRule {
            prefix: "GoogleSlides".into(),
            contains: vec![
                "presentation".into(),
                "page_thumbnail".into(),
                "get_page".into(),
            ],
            strip: vec!["presentation".into()],
        },
        ToolGroupRule {
            prefix: "GoogleDocs".into(),
            contains: vec![
                "_doc".into(),
                "doc_".into(),
                "document".into(),
                "paragraph".into(),
                "table_with_data".into(),
                "table_structure".into(),
                "find_and_replace".into(),
            ],
            strip: vec!["doc".into(), "document".into()],
        },
        ToolGroupRule {
            prefix: "GoogleCalendar".into(),
            contains: vec!["event".into(), "calendar".into(), "freebusy".into()],
            strip: vec!["calendar".into()],
        },
        ToolGroupRule {
            prefix: "GoogleContacts".into(),
            contains: vec!["contact".into()],
            strip: vec!["contact".into(), "contacts".into()],
        },
        ToolGroupRule {
            prefix: "GoogleTasks".into(),
            contains: vec!["task".into()],
            strip: vec!["task".into(), "tasks".into()],
        },
        ToolGroupRule {
            prefix: "GoogleChat".into(),
            contains: vec![
                "spaces".into(),
                "reaction".into(),
                "chat_".into(),
                "send_message".into(),
                "get_messages".into(),
                "search_messages".into(),
            ],
            strip: vec!["chat".into()],
        },
        ToolGroupRule {
            prefix: "GoogleForms".into(),
            contains: vec!["form".into()],
            strip: vec!["form".into()],
        },
        ToolGroupRule {
            prefix: "GoogleAppsScript".into(),
            contains: vec![
                "script".into(),
                "deployment".into(),
                "version".into(),
                "trigger_code".into(),
                "publish_settings".into(),
            ],
            strip: vec!["script".into()],
        },
        ToolGroupRule {
            prefix: "GoogleAuth".into(),
            contains: vec!["google_auth".into()],
            strip: vec!["google_auth".into()],
        },
        ToolGroupRule {
            prefix: "GoogleSearch".into(),
            contains: vec!["search_engine".into(), "search_custom".into()],
            strip: vec![],
        },
    ]
}

/// The name the Google Workspace MCP server reports for itself.
const GOOGLE_WORKSPACE_REPORTED_NAME: &str = "google_workspace";

/// The group rules a server gets when its config carries none of its own.
///
/// Google Workspace is known by what the server says it is, so it is grouped
/// under any name the owner gave it. A server named `workspace` is still
/// taken for one before it has connected and said so.
fn builtin_group_rules(
    server_name: &str,
    reported_name: Option<&str>,
) -> Option<Vec<crate::config::ToolGroupRule>> {
    let is_google_workspace =
        server_name == "workspace" || reported_name == Some(GOOGLE_WORKSPACE_REPORTED_NAME);
    is_google_workspace.then(default_workspace_rules)
}

/// The group rules `server_name` sorts its tools by: those its config
/// gives, else the built-in ones, if any.
pub fn group_rules(
    server_name: &str,
    server: &crate::config::ServerConfig,
    reported_name: Option<&str>,
) -> Option<Vec<crate::config::ToolGroupRule>> {
    if server.tool_groups.is_empty() {
        builtin_group_rules(server_name, reported_name)
    } else {
        Some(server.tool_groups.clone())
    }
}

/// Every prefix a tool of `server_name` can be listed under: each group's,
/// and the server's own for a tool no group takes. A prefix two servers
/// share gets the server added (see [`prefixes_for_servers`]); which ones
/// do depends on the tools both list, so it is not known from the config.
pub fn server_prefixes(
    server_name: &str,
    server: &crate::config::ServerConfig,
    reported_name: Option<&str>,
) -> Vec<String> {
    let mut prefixes: Vec<String> = group_rules(server_name, server, reported_name)
        .unwrap_or_default()
        .into_iter()
        .map(|rule| rule.prefix)
        .collect();
    let own = format_server_prefix(server_name);
    if !prefixes.contains(&own) {
        prefixes.push(own);
    }
    prefixes
}

/// A tool as [`server_tool_patterns`] needs it.
#[derive(Debug, Clone, Copy)]
pub struct ListedTool<'a> {
    pub name: &'a str,
    pub server: &'a str,
}

/// The `disabled_tools` patterns that switch every tool of `server` off or
/// on, in the order to change them.
///
/// `listed` is what the running daemon lists. A prefix only this server's
/// tools are listed under gives a wildcard, so a tool it adds later is
/// covered too; under a prefix another server's tools share, each tool is
/// named. Without a list there is a wildcard for each prefix the config
/// says the server can have. Switching on also names each of its tools that
/// was switched off by name.
pub fn server_tool_patterns(
    config: &crate::config::Config,
    server_name: &str,
    listed: Option<&[ListedTool<'_>]>,
    enabling: bool,
) -> Vec<String> {
    let delimiter = config.prefix_delimiter.as_str();
    let mut patterns: Vec<String> = match (listed, config.servers.get(server_name)) {
        (Some(tools), _) => {
            // Patterns match without regard to case.
            let prefix_of = |name: &str| {
                name.split_once(delimiter)
                    .map(|(prefix, _)| prefix.to_ascii_lowercase())
            };
            let shared: std::collections::HashSet<String> = tools
                .iter()
                .filter(|tool| tool.server != server_name)
                .filter_map(|tool| prefix_of(tool.name))
                .collect();
            let mut patterns: Vec<String> = tools
                .iter()
                .filter(|tool| tool.server == server_name)
                .map(|tool| match tool.name.split_once(delimiter) {
                    Some((prefix, _)) if !shared.contains(&prefix.to_ascii_lowercase()) => {
                        format!("{prefix}{delimiter}*")
                    }
                    _ => tool.name.to_string(),
                })
                .collect();
            patterns.sort();
            patterns.dedup();
            patterns
        }
        (None, Some(server)) if config.enable_prefix => server_prefixes(server_name, server, None)
            .into_iter()
            .map(|prefix| format!("{prefix}{delimiter}*"))
            .collect(),
        (None, _) => Vec::new(),
    };
    if enabling {
        let named: Vec<String> = config
            .disabled_tools
            .iter()
            .filter(|entry| {
                !entry.contains('*') && crate::tool_patterns::is_disabled_tool(&patterns, entry)
            })
            .cloned()
            .collect();
        patterns.extend(named);
        patterns.dedup();
        // A tool cannot be switched on while a wildcard still covers it.
        patterns.sort_by_key(|pattern| !pattern.contains('*'));
    }
    patterns
}

/// The prefixes under which two servers have a tool of the same name.
///
/// Each claim is a server, the prefix it puts a tool under, and the tool's
/// name. Two servers claiming one name would leave one tool: the second
/// would replace the first without a word.
fn shared_prefixes<'a>(
    claims: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> std::collections::HashSet<String> {
    let mut servers: std::collections::HashMap<(&str, &str), std::collections::HashSet<&str>> =
        std::collections::HashMap::new();
    for (server, prefix, name) in claims {
        servers.entry((prefix, name)).or_default().insert(server);
    }
    servers
        .into_iter()
        .filter(|(_, servers)| servers.len() > 1)
        .map(|((prefix, _), _)| prefix.to_string())
        .collect()
}

/// A shared prefix with the server added, so `Gmail` from `google-work`
/// becomes `GmailGoogleWork`.
pub(crate) fn prefix_for_server(prefix: &str, server_name: &str) -> String {
    let mut qualified = prefix.to_string();
    for word in server_name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        qualified.push_str(&format_server_prefix(word));
    }
    qualified
}

/// The prefix each server gets for a prefix it shares, keyed by
/// `(prefix, server)`. Server names that read the same once punctuation is
/// dropped (`google-work`, `google_work`) are told apart by a number, given
/// in name order so it does not move between refreshes. A number is passed
/// over when the result is a prefix already in use, here or in `in_use`:
/// `Git` numbered 2 must not land on a server called `git2`.
fn prefixes_for_servers<'a>(
    claims: impl IntoIterator<Item = (&'a str, &'a str)>,
    in_use: impl IntoIterator<Item = &'a str>,
) -> std::collections::HashMap<(String, String), String> {
    let claims: std::collections::BTreeSet<(&str, &str)> = claims.into_iter().collect();
    // Every unnumbered prefix belongs to the first server that reads that way.
    let unnumbered: std::collections::HashSet<String> = claims
        .iter()
        .map(|(prefix, server)| prefix_for_server(prefix, server))
        .collect();
    let mut taken: std::collections::HashSet<String> =
        in_use.into_iter().map(str::to_string).collect();
    claims
        .into_iter()
        .map(|(prefix, server)| {
            let unnumbered_prefix = prefix_for_server(prefix, server);
            let qualified = if taken.contains(&unnumbered_prefix) {
                (2usize..)
                    .map(|n| format!("{unnumbered_prefix}{n}"))
                    .find(|name| !taken.contains(name) && !unnumbered.contains(name))
                    .unwrap_or(unnumbered_prefix)
            } else {
                unnumbered_prefix
            };
            taken.insert(qualified.clone());
            ((prefix.to_string(), server.to_string()), qualified)
        })
        .collect()
}

/// How one server's tools are named, from its config and what it says it is.
pub struct ServerNaming<'a> {
    server: &'a str,
    settings: Option<&'a crate::config::ServerConfig>,
    groups: Option<Vec<crate::config::ToolGroupRule>>,
}

/// The names one tool may be listed by, before it is known which of them
/// another tool also has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameChoice {
    pub server: String,
    pub prefix: String,
    /// Without the words its prefix already says.
    pub short: String,
    pub full: String,
}

/// The name a tool is listed by, and the prefix and name it is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedName {
    pub prefix: String,
    pub name: String,
    pub wire: String,
}

impl<'a> ServerNaming<'a> {
    pub fn new(
        server: &'a str,
        settings: Option<&'a crate::config::ServerConfig>,
        reported_name: Option<&str>,
    ) -> Self {
        Self {
            server,
            settings,
            groups: settings.and_then(|settings| group_rules(server, settings, reported_name)),
        }
    }

    /// The tool this server calls `own`, renamed by the owner and made
    /// snake_case.
    pub(crate) fn tidy_name(&self, own: &str) -> String {
        let renamed = self
            .settings
            .and_then(|settings| settings.tool_renames.get(own))
            .map_or(own, String::as_str);
        sanitize_tool_name(renamed)
    }

    /// The names the tool this server calls `own` may be listed by.
    pub fn choice(&self, own: &str) -> NameChoice {
        let full = self.tidy_name(own);
        let choice = |prefix, short, full| NameChoice {
            server: self.server.to_string(),
            prefix,
            short,
            full,
        };
        let Some(groups) = &self.groups else {
            let name = without_server_name(&full, self.server).to_string();
            return choice(format_server_prefix(self.server), name.clone(), name);
        };
        match classify_with_rules(&full, groups) {
            Some(group) => {
                let short = strip_keywords(&group.name, &group.strip_keywords);
                choice(group.prefix, short, group.name)
            }
            None => choice(format_server_prefix(self.server), full.clone(), full),
        }
    }
}

/// The name each of `choices` is listed by, in the same order, once all are
/// known. Two servers with one name for a tool would leave one tool, so each
/// gets its prefix with its own name added. A short name two tools share is
/// given to neither: both keep their full one. `delimiter` stands between a
/// prefix and a name, and `prefixed` says whether tools get a prefix at all
/// when no other tool has their name.
pub fn listed_names(
    mut choices: Vec<NameChoice>,
    prefixed: bool,
    delimiter: &str,
) -> Vec<ListedName> {
    let shared = shared_prefixes(choices.iter().flat_map(|c| {
        [&c.short, &c.full].map(|name| (c.server.as_str(), c.prefix.as_str(), name.as_str()))
    }));
    if !shared.is_empty() {
        let qualified = prefixes_for_servers(
            choices
                .iter()
                .filter(|c| shared.contains(&c.prefix))
                .map(|c| (c.prefix.as_str(), c.server.as_str())),
            choices
                .iter()
                .filter(|c| !shared.contains(&c.prefix))
                .map(|c| c.prefix.as_str()),
        );
        for c in &mut choices {
            if let Some(prefix) = qualified.get(&(c.prefix.clone(), c.server.clone())) {
                c.prefix = prefix.clone();
            }
        }
    }

    let short_wire = |c: &NameChoice| {
        if prefixed {
            build_wire_name(&c.prefix, &c.short, delimiter)
        } else {
            c.short.clone()
        }
    };
    let mut claims: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for c in &choices {
        *claims.entry(short_wire(c)).or_default() += 1;
    }
    choices
        .into_iter()
        .map(|c| {
            let wire = short_wire(&c);
            if claims[&wire] == 1 {
                ListedName {
                    prefix: c.prefix,
                    name: c.short,
                    wire,
                }
            } else {
                ListedName {
                    wire: build_wire_name(&c.prefix, &c.full, delimiter),
                    prefix: c.prefix,
                    name: c.full,
                }
            }
        })
        .collect()
}

/// The names a tool has under the other naming of its server: without the
/// server added to its prefix, and with it. A tool switched off or kept from
/// a client under one name stays so under the other, so adding or removing a
/// second account does not turn it back on.
pub fn other_names(wire_name: &str, server_name: &str, delimiter: &str) -> Vec<String> {
    let Some((prefix, rest)) = wire_name.split_once(delimiter) else {
        return Vec::new();
    };
    let suffix = prefix_for_server("", server_name);
    if suffix.is_empty() {
        return Vec::new();
    }
    let mut names = vec![format!("{prefix}{suffix}{delimiter}{rest}")];
    let unnumbered = prefix.trim_end_matches(|c: char| c.is_ascii_digit());
    if let Some(base) = unnumbered.strip_suffix(&suffix).filter(|b| !b.is_empty()) {
        names.push(format!("{base}{delimiter}{rest}"));
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool<'a>(name: &'a str, server: &'a str) -> ListedTool<'a> {
        ListedTool { name, server }
    }

    /// A server's tools are the ones the router routes to it, whatever
    /// prefix they are listed under: a group's, or one with a second
    /// account's name added. A prefix another server's tools also carry is
    /// not taken whole.
    #[test]
    fn a_servers_tools_are_the_ones_routed_to_it() {
        let config = crate::config::Config::default();
        let patterns = |tools: &[ListedTool], server: &str| {
            server_tool_patterns(&config, server, Some(tools), false)
        };
        let tools = [
            tool("GmailWorkspace__search_messages", "workspace"),
            tool("GmailWorkspace__send_message", "workspace"),
            tool("GoogleDrive__list_items", "workspace"),
            tool("Workspace__render_page_to_image", "workspace"),
            tool("GmailGoogleWork__search_messages", "google-work"),
            tool("GoogleDrive__empty_trash", "drive-extras"),
            tool("Slack__search_messages", "slack"),
            tool("SlackWork__search_messages", "slack-work"),
        ];
        assert_eq!(
            patterns(&tools, "workspace"),
            [
                "GmailWorkspace__*",
                "GoogleDrive__list_items",
                "Workspace__*",
            ]
        );
        assert_eq!(patterns(&tools, "slack"), ["Slack__*"]);
        assert!(patterns(&tools, "github").is_empty());
    }

    /// The wildcard goes first, since no tool it covers can be switched on
    /// before it.
    #[test]
    fn switching_a_server_on_covers_its_tools_that_were_off_by_name() {
        let config = crate::config::Config {
            disabled_tools: ["Slack__post", "GitHub__fork", "Slack__*"]
                .map(String::from)
                .to_vec(),
            ..Default::default()
        };
        let tools = [tool("Slack__post", "slack"), tool("GitHub__fork", "github")];
        assert_eq!(
            server_tool_patterns(&config, "slack", Some(&tools), true),
            ["Slack__*", "Slack__post"]
        );
        assert_eq!(
            server_tool_patterns(&config, "slack", Some(&tools), false),
            ["Slack__*"]
        );
    }

    #[test]
    fn google_workspace_is_grouped_under_any_name() {
        assert!(builtin_group_rules("workspace", None).is_some());
        assert!(builtin_group_rules("google-work", Some("google_workspace")).is_some());
        assert!(builtin_group_rules("google-work", None).is_none());
        assert!(builtin_group_rules("slack", Some("Slack MCP Server")).is_none());
    }

    #[test]
    fn a_prefix_two_servers_share_is_told_apart_by_server() {
        let shared = shared_prefixes([
            ("workspace", "Gmail", "search_messages"),
            ("workspace", "Gmail", "send_message"),
            ("google-work", "Gmail", "search_messages"),
            // One prefix, different tools: nothing is lost, nothing changes.
            ("workspace", "GoogleDrive", "list_items"),
            ("drive-extras", "GoogleDrive", "empty_trash"),
            ("slack", "Slack", "search_messages"),
        ]);
        assert_eq!(
            shared,
            std::collections::HashSet::from(["Gmail".to_string()])
        );
        assert_eq!(prefix_for_server("Gmail", "google-work"), "GmailGoogleWork");
        assert_eq!(prefix_for_server("Gmail", "workspace"), "GmailWorkspace");
    }

    #[test]
    fn servers_whose_names_read_alike_still_get_their_own_prefix() {
        let key = |server: &str| ("Gmail".to_string(), server.to_string());
        let prefixes = prefixes_for_servers(
            [
                ("Gmail", "workspace"),
                ("Gmail", "google_work"),
                ("Gmail", "google-work"),
                ("Gmail", "google-work"),
            ],
            [],
        );
        assert_eq!(prefixes[&key("workspace")], "GmailWorkspace");
        // Numbered in name order, so a refresh gives the same answer.
        assert_eq!(prefixes[&key("google-work")], "GmailGoogleWork");
        assert_eq!(prefixes[&key("google_work")], "GmailGoogleWork2");
    }

    #[test]
    fn a_number_never_lands_on_a_prefix_another_server_has() {
        let key = |server: &str| ("Gmail".to_string(), server.to_string());
        // `work` and `work_` read alike, and a third server reads as the
        // name the second of them would be numbered to.
        let prefixes = prefixes_for_servers(
            [("Gmail", "work"), ("Gmail", "work_"), ("Gmail", "work2")],
            ["GmailWork3"],
        );
        assert_eq!(prefixes[&key("work")], "GmailWork");
        assert_eq!(prefixes[&key("work2")], "GmailWork2");
        assert_eq!(prefixes[&key("work_")], "GmailWork4");
        let all: std::collections::HashSet<_> = prefixes.values().collect();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn a_tool_is_known_by_its_name_with_and_without_the_server() {
        // Before a second account: the name it would get.
        assert_eq!(
            other_names("Gmail__send_message", "workspace", "__"),
            ["GmailWorkspace__send_message"]
        );
        // After: the name it had, numbered or not.
        assert!(
            other_names("GmailWorkspace__send_message", "workspace", "__")
                .contains(&"Gmail__send_message".to_string())
        );
        assert!(
            other_names("GmailGoogleWork2__send_message", "google_work", "__")
                .contains(&"Gmail__send_message".to_string())
        );
        // A prefix that is only the server's name has nothing under it.
        assert_eq!(
            other_names("Slack__users_search", "slack", "__"),
            ["SlackSlack__users_search"]
        );
        assert!(other_names("unprefixed", "slack", "__").is_empty());
    }

    #[test]
    fn a_tool_keeps_its_short_name_unless_another_has_it() {
        let named = |server: &str, tools: &[&str], prefixed| {
            let config = crate::config::ServerConfig::default();
            let naming = ServerNaming::new(server, Some(&config), None);
            let choices = tools.iter().map(|tool| naming.choice(tool)).collect();
            listed_names(choices, prefixed, "__")
                .into_iter()
                .map(|named| named.wire)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            named("workspace", &["search_gmail_messages", "getHTTPPage"], true),
            ["Gmail__search_messages", "Workspace__get_http_page"]
        );
        assert_eq!(
            named(
                "workspace",
                &["list_gmail_labels", "gmail_list_labels"],
                true
            ),
            ["Gmail__list_gmail_labels", "Gmail__gmail_list_labels"]
        );
        // The server's name says nothing its prefix does not.
        assert_eq!(
            named("slack", &["slack_send", "list-slack"], true),
            ["Slack__send", "Slack__list"]
        );
        assert_eq!(named("slack", &["slack_send"], false), ["send"]);
    }

    #[test]
    fn sanitize_hyphens_to_underscores() {
        assert_eq!(sanitize_tool_name("create-comment"), "create_comment");
        assert_eq!(
            sanitize_tool_name("query-database-view"),
            "query_database_view"
        );
    }

    #[test]
    fn sanitize_camel_case_to_snake() {
        assert_eq!(sanitize_tool_name("listProjects"), "list_projects");
        assert_eq!(sanitize_tool_name("whoAmI"), "who_am_i");
        assert_eq!(sanitize_tool_name("getHTTPResponse"), "get_http_response");
    }

    #[test]
    fn sanitize_dots_to_underscores() {
        assert_eq!(sanitize_tool_name("admin.tools.list"), "admin_tools_list");
    }

    #[test]
    fn sanitize_already_snake_case_unchanged() {
        assert_eq!(sanitize_tool_name("get_events"), "get_events");
        assert_eq!(sanitize_tool_name("search_messages"), "search_messages");
    }

    #[test]
    fn sanitize_preserves_numbers() {
        assert_eq!(sanitize_tool_name("DATA_EXPORT_v2"), "data_export_v2");
    }

    #[test]
    fn sanitize_mixed() {
        assert_eq!(sanitize_tool_name("fetch-graph-data"), "fetch_graph_data");
        assert_eq!(sanitize_tool_name("get-documentation"), "get_documentation");
    }

    #[test]
    fn capitalize_server_name() {
        assert_eq!(format_server_prefix("slack"), "Slack");
        assert_eq!(format_server_prefix("imessage"), "IMessage");
        assert_eq!(format_server_prefix("context7"), "Context7");
        assert_eq!(format_server_prefix("supabase"), "Supabase");
        assert_eq!(format_server_prefix("supermemory"), "Supermemory");
        assert_eq!(format_server_prefix("exa"), "Exa");
        assert_eq!(format_server_prefix("Gmail"), "Gmail"); // already capitalized
        assert_eq!(format_server_prefix("github"), "GitHub");
    }

    #[test]
    fn generate_title_basic() {
        assert_eq!(
            generate_title("Slack", "search_messages"),
            "Slack: Search Messages"
        );
        assert_eq!(
            generate_title("Gmail", "get_messages_content_batch"),
            "Gmail: Get Messages Content Batch"
        );
        assert_eq!(generate_title("Notion", "search"), "Notion: Search");
        assert_eq!(generate_title("Calendar", "list"), "Calendar: List");
    }

    #[test]
    fn classify_with_rules_matches_defaults() {
        let rules = default_workspace_rules();
        let test_cases = vec![
            ("search_gmail_messages", "Gmail"),
            ("create_drive_folder", "GoogleDrive"),
            ("create_sheet", "GoogleSheets"),
            ("create_spreadsheet", "GoogleSheets"),
            ("get_presentation", "GoogleSlides"),
            ("get_doc_content", "GoogleDocs"),
            ("get_events", "GoogleCalendar"),
            ("get_contact", "GoogleContacts"),
            ("list_tasks", "GoogleTasks"),
            ("send_message", "GoogleChat"),
            ("create_form", "GoogleForms"),
            ("run_script_function", "GoogleAppsScript"),
            ("start_google_auth", "GoogleAuth"),
            ("search_custom", "GoogleSearch"),
        ];
        for (tool, expected_prefix) in test_cases {
            let result = classify_with_rules(tool, &rules);
            assert!(result.is_some(), "rule should match: {tool}");
            let r = result.unwrap();
            assert_eq!(r.prefix, expected_prefix, "wrong prefix for {tool}");
            assert_eq!(r.name, tool, "tool name should be unmodified for {tool}");
        }
    }

    #[test]
    fn classify_with_rules_no_match_returns_none() {
        let rules = default_workspace_rules();
        assert!(classify_with_rules("some_new_tool", &rules).is_none());
    }

    #[test]
    fn classify_with_custom_rules() {
        use crate::config::ToolGroupRule;
        let rules = vec![
            ToolGroupRule {
                prefix: "Outlook".into(),
                contains: vec!["mail".into(), "outlook".into()],
                strip: vec!["mail".into()],
            },
            ToolGroupRule {
                prefix: "Teams".into(),
                contains: vec!["teams".into(), "channel".into()],
                strip: vec!["teams".into()],
            },
        ];
        let r = classify_with_rules("send_mail", &rules).unwrap();
        assert_eq!(r.prefix, "Outlook");
        assert_eq!(r.name, "send_mail");
        assert_eq!(r.strip_keywords, vec!["mail"]);

        let r = classify_with_rules("list_channels", &rules).unwrap();
        assert_eq!(r.prefix, "Teams");
        assert_eq!(r.name, "list_channels");
        assert_eq!(r.strip_keywords, vec!["teams"]); // strip is "teams", not "channel"

        assert!(classify_with_rules("unknown_tool", &rules).is_none());
    }

    #[test]
    fn strip_keywords_applies_strip_list() {
        // Gmail: strip "gmail"
        assert_eq!(
            strip_keywords("get_gmail_message_content", &["gmail".into()]),
            "get_message_content"
        );
        // GoogleCalendar: strip "calendar" but NOT "event"
        assert_eq!(
            strip_keywords("list_calendars", &["calendar".into()]),
            "list_calendars"
        ); // "calendars" != "calendar" at word boundary
        assert_eq!(
            strip_keywords("manage_event", &["calendar".into()]),
            "manage_event"
        ); // no match
        // GoogleAppsScript: strip "script" but NOT "version"/"deployment"
        assert_eq!(
            strip_keywords("run_script_function", &["script".into()]),
            "run_function"
        );
        assert_eq!(
            strip_keywords("create_version", &["script".into()]),
            "create_version"
        ); // no match
    }

    // ---- strip_keyword tests ----

    #[test]
    fn strip_keyword_prefix() {
        assert_eq!(
            strip_keyword("gmail_message_content", "gmail"),
            "message_content"
        );
        assert_eq!(strip_keyword("drive_file_content", "drive"), "file_content");
    }

    #[test]
    fn strip_keyword_suffix() {
        assert_eq!(strip_keyword("create_sheet", "sheet"), "create");
        assert_eq!(strip_keyword("batch_update_form", "form"), "batch_update");
        assert_eq!(strip_keyword("get_presentation", "presentation"), "get");
    }

    #[test]
    fn strip_keyword_infix() {
        assert_eq!(
            strip_keyword("get_gmail_message_content", "gmail"),
            "get_message_content"
        );
        assert_eq!(strip_keyword("search_drive_files", "drive"), "search_files");
    }

    #[test]
    fn strip_keyword_full_match_keeps_original() {
        assert_eq!(strip_keyword("get_page", "get_page"), "get_page");
        assert_eq!(
            strip_keyword("search_custom", "search_custom"),
            "search_custom"
        );
    }

    #[test]
    fn strip_keyword_no_word_boundary_keeps_original() {
        // "spreadsheet" doesn't match "spreadsheets" at word boundary
        assert_eq!(
            strip_keyword("list_spreadsheets", "spreadsheet"),
            "list_spreadsheets"
        );
        // "script" doesn't match at word boundary inside "create_version"
        assert_eq!(strip_keyword("create_version", "script"), "create_version");
    }

    #[test]
    fn strip_keyword_multi_word() {
        // Multi-word keywords like "google_auth"
        assert_eq!(strip_keyword("start_google_auth", "google_auth"), "start");
        // "doc_" as keyword — only the "doc" word
        assert_eq!(strip_keyword("get_doc_content", "doc"), "get_content");
    }

    #[test]
    fn enrichment_works_after_sanitization() {
        // Simulate the full pipeline: original kebab-case -> sanitize -> enrich
        use crate::enrichment::normalize_annotations;
        use rmcp::model::Tool;
        use std::borrow::Cow;
        use std::sync::Arc;

        // Original name from Notion: "get-comments" (hyphens)
        let original = "get-comments";
        let sanitized = sanitize_tool_name(original);
        assert_eq!(sanitized, "get_comments");

        // Create tool with sanitized name (as refresh_tools does before enrichment)
        let mut tool = Tool::new(
            Cow::Owned(sanitized),
            Cow::Borrowed("Get comments"),
            Arc::new(serde_json::Map::new()),
        );

        // Enrich should detect get_* pattern
        normalize_annotations(&mut tool, "get_comments");
        assert_eq!(
            tool.annotations.as_ref().unwrap().read_only_hint,
            Some(true),
            "get_comments should be detected as read-only after sanitization"
        );
    }
}
