//! What Plug lists right now: every routed tool, resource and prompt, built
//! whole by a refresh and swapped in at once.

use super::*;
use crate::tool_naming::{INTERNAL_SERVER_ID, ServerNaming};

/// One tool Plug lists, and everything a call to it is decided by. A name a
/// caller gives becomes one of these through [`ToolTable::resolve`], so no
/// rule is ever asked about the caller's spelling.
#[derive(Clone, Debug)]
pub struct RoutedTool {
    /// The tool as Plug lists it. Its annotations are the ones in effect.
    pub tool: Tool,
    /// What a call to it reaches. `None` for one of Plug's own tools.
    pub behind: Option<ServerTool>,
    /// The annotations its server declared.
    pub declared: Option<ToolAnnotations>,
    /// The annotations Plug read from the tool itself.
    pub inferred: Option<ToolAnnotations>,
}

impl RoutedTool {
    /// One of Plug's own tools, which routes to no server.
    pub(crate) fn plugs_own(tool: Tool) -> Self {
        Self {
            behind: None,
            declared: None,
            inferred: tool.annotations.clone(),
            tool,
        }
    }

    pub fn listed(&self) -> &str {
        self.tool.name.as_ref()
    }

    /// The server it belongs to, as reports name it.
    pub fn server_id(&self) -> &str {
        self.behind
            .as_ref()
            .map_or(INTERNAL_SERVER_ID, |behind| &behind.server)
    }

    /// Its server's own name for it.
    pub fn own_name(&self) -> &str {
        self.behind
            .as_ref()
            .map_or(self.listed(), |behind| &behind.tool)
    }

    /// What a result of this tool is kept with.
    pub(crate) fn source(&self) -> ToolSource {
        ToolSource {
            listed: self.listed().to_string(),
            behind: self.behind.clone(),
        }
    }

    /// Whether the tool only reads, so a watch may call it again and again.
    /// Only the server's own word counts. Plug's reading of a tool's name is
    /// a guess, good for sorting a list and not for calling something on a
    /// timer: `get_and_clear` reads as harmless.
    pub fn safe_to_repeat(&self) -> bool {
        self.declared
            .as_ref()
            .is_some_and(|hints| hints.read_only_hint == Some(true))
    }

    /// Whether a call that reached the server and lost the answer may be
    /// sent again: the server says the tool only reads, or that a second run
    /// has no further effect. Only the server's own word counts.
    pub(crate) fn may_resend(&self) -> bool {
        self.safe_to_repeat()
            || self
                .declared
                .as_ref()
                .is_some_and(|hints| hints.idempotent_hint == Some(true))
    }

    /// Whether a client that read `earlier` would now see another tool.
    fn drifted_from(&self, earlier: &Self) -> bool {
        self.tool.description != earlier.tool.description
            || self.tool.title != earlier.tool.title
            || self.tool.input_schema != earlier.tool.input_schema
            || self.tool.annotations != earlier.tool.annotations
    }
}

/// The routed tools in listing order, found by any name a call may use.
#[derive(Clone, Default)]
pub(crate) struct ToolTable {
    entries: Vec<Arc<RoutedTool>>,
    /// The same tools as clients are listed them, kept so a listing that
    /// filters nothing copies nothing.
    listing: Arc<Vec<Tool>>,
    by_listed: HashMap<String, usize>,
    by_lowercase: HashMap<String, usize>,
    by_server: HashMap<String, Vec<usize>>,
    /// A server's own name for a tool, which several servers may use.
    by_own: HashMap<String, Vec<usize>>,
}

impl ToolTable {
    /// `tools` in the order they are to be listed.
    pub(crate) fn new(tools: Vec<RoutedTool>) -> Self {
        let mut table = Self {
            listing: Arc::new(tools.iter().map(|entry| entry.tool.clone()).collect()),
            ..Self::default()
        };
        for (index, entry) in tools.iter().enumerate() {
            let listed = entry.listed();
            table.by_listed.insert(listed.to_string(), index);
            table
                .by_lowercase
                .entry(listed.to_ascii_lowercase())
                .or_insert(index);
            if let Some(behind) = &entry.behind {
                table
                    .by_server
                    .entry(behind.server.clone())
                    .or_default()
                    .push(index);
                table
                    .by_own
                    .entry(behind.tool.clone())
                    .or_default()
                    .push(index);
            }
        }
        table.entries = tools.into_iter().map(Arc::new).collect();
        table
    }

    pub(crate) fn listing(&self) -> &Arc<Vec<Tool>> {
        &self.listing
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Arc<RoutedTool>> {
        self.entries.iter()
    }

    /// `server`'s tools, in listing order.
    pub(crate) fn of_server(&self, server: &str) -> impl Iterator<Item = &Arc<RoutedTool>> {
        self.by_server
            .get(server)
            .into_iter()
            .flatten()
            .map(|&index| &self.entries[index])
    }

    /// The tool a call to `name` reaches. `name` is the listed name, or that
    /// name in another casing, or the server's own name when exactly one
    /// listed tool carries it: an MCP App calls its server's tools by those.
    pub(crate) fn resolve(&self, name: &str) -> Option<&Arc<RoutedTool>> {
        self.listed(name)
            .or_else(|| match self.by_own.get(name).map(Vec::as_slice) {
                Some([only]) => Some(&self.entries[*only]),
                _ => None,
            })
    }

    /// The tool listed as `name`, in any casing.
    pub(crate) fn listed(&self, name: &str) -> Option<&Arc<RoutedTool>> {
        self.by_listed
            .get(name)
            .or_else(|| self.by_lowercase.get(&name.to_ascii_lowercase()))
            .map(|&index| &self.entries[index])
    }

    /// The tool `server` itself calls `own`.
    pub(crate) fn resolve_own(&self, server: &str, own: &str) -> Option<&Arc<RoutedTool>> {
        self.by_own
            .get(own)?
            .iter()
            .map(|&index| &self.entries[index])
            .find(|entry| entry.server_id() == server)
    }

    /// The names listed in both this table and `earlier` whose definition
    /// changed in between.
    pub(crate) fn drifted_since(&self, earlier: &Self) -> Vec<&str> {
        let mut drifted: Vec<&str> = self
            .iter()
            .filter(|entry| {
                earlier
                    .by_listed
                    .get(entry.listed())
                    .is_some_and(|&index| entry.drifted_from(&earlier.entries[index]))
            })
            .map(|entry| entry.listed())
            .collect();
        drifted.sort_unstable();
        drifted
    }
}

/// Atomically-swapped catalog, built once at `refresh_tools()` time, so a
/// listing reads it without rebuilding.
#[derive(Clone)]
pub(crate) struct RouterSnapshot {
    /// Every routed tool, priority-sorted.
    pub tools: ToolTable,
    /// What a Bridge client is listed before it loads any tool: Plug's
    /// search tool, unless `disabled_tools` hides it.
    pub meta_tools_all: Arc<Vec<Tool>>,
    /// What a legacy meta-tool client is listed, less what `disabled_tools`
    /// hides.
    pub legacy_meta_tools: Arc<Vec<Tool>>,
    /// Routed resources for downstream list responses.
    pub resources_all: Arc<Vec<Resource>>,
    /// Routed resource templates for downstream list responses.
    pub resource_templates_all: Arc<Vec<ResourceTemplate>>,
    /// Routed prompts for downstream list responses.
    pub prompts_all: Arc<Vec<Prompt>>,
    /// Canonical resource URI → upstream server.
    pub resource_routes: HashMap<String, String>,
    /// Routed prompt name → (server name, original prompt name).
    pub prompt_routes: HashMap<String, (String, String)>,
}

impl Default for RouterSnapshot {
    /// No server's tools, resources or prompts: only Plug's own meta tools.
    fn default() -> Self {
        Self {
            tools: ToolTable::default(),
            meta_tools_all: Arc::new(build_meta_tools()),
            legacy_meta_tools: Arc::new(build_legacy_meta_tools()),
            resources_all: Arc::default(),
            resource_templates_all: Arc::default(),
            prompts_all: Arc::default(),
            resource_routes: HashMap::new(),
            prompt_routes: HashMap::new(),
        }
    }
}

/// One pass's answers from the servers, and what naming them needs.
pub(super) struct Fetched {
    pub tools: Vec<(String, Tool)>,
    pub resources: Vec<(String, Resource)>,
    pub resource_templates: Vec<(String, ResourceTemplate)>,
    pub prompts: Vec<(String, Prompt)>,
    /// Every server named above.
    pub servers: HashMap<String, FetchedServer>,
}

#[derive(Default)]
pub(super) struct FetchedServer {
    pub settings: Option<Arc<crate::config::ServerConfig>>,
    pub metadata: Option<crate::types::UpstreamServerMetadata>,
}

impl FetchedServer {
    pub(super) fn naming<'a>(&'a self, name: &'a str) -> ServerNaming<'a> {
        ServerNaming::new(
            name,
            self.settings.as_deref(),
            self.metadata.as_ref().map(|said| said.name.as_str()),
        )
    }

    fn icons(&self) -> Option<Vec<Icon>> {
        self.metadata.as_ref()?.icons.clone()
    }
}

/// Everything Plug lists for `fetched`. `disabled_tools` is lowercased.
pub(super) fn build_snapshot(
    fetched: Fetched,
    config: &RouterConfig,
    disabled_tools: &[String],
) -> RouterSnapshot {
    let Fetched {
        tools,
        resources,
        resource_templates,
        prompts,
        servers,
    } = fetched;
    // Peer metadata is admitted before a descriptor enters the catalog, in
    // the order the lists are built.
    let mut budget = CatalogMetadataBudget::default();
    let tools = build_tools(tools, &servers, config, disabled_tools, &mut budget);
    // Plug's name, title and icons for something a server lists. Returns the
    // server's own name for it.
    let present = |server: &str,
                   prefixed: bool,
                   name: &mut String,
                   title: &mut Option<String>,
                   icons: &mut Option<Vec<Icon>>| {
        let prefix = crate::tool_naming::format_server_prefix(server);
        if title.is_none() {
            *title = Some(crate::tool_naming::generate_title(&prefix, name));
        }
        *icons = normalized_icons_with_fallback(
            icons.as_deref(),
            servers.get(server).and_then(FetchedServer::icons),
        );
        let wire = if prefixed {
            crate::tool_naming::build_wire_name(&prefix, name, &config.prefix_delimiter)
        } else {
            name.clone()
        };
        std::mem::replace(name, wire)
    };

    let mut resource_routes: HashMap<String, String> = HashMap::new();
    let mut resources_all = Vec::new();
    for (server, mut resource) in resources {
        budget.admit(&server, &mut resource.meta, "resource");
        if let Cow::Owned(named) = skills::outward(&server, &resource.uri) {
            resource.uri = named;
        }
        present(
            &server,
            config.enable_prefix,
            &mut resource.name,
            &mut resource.title,
            &mut resource.icons,
        );
        let owner = resource_routes
            .entry(resource.uri.clone())
            .or_insert_with(|| server.clone());
        if *owner != server {
            tracing::warn!(
                uri = %resource.uri,
                first_server = %owner,
                ignored_server = %server,
                "resource URI collision detected; keeping first route"
            );
        }
        resources_all.push(resource);
    }
    resources_all.sort_by(|a, b| a.name.cmp(&b.name));

    let mut resource_templates_all = Vec::new();
    for (server, mut template) in resource_templates {
        budget.admit(&server, &mut template.meta, "resource-template");
        if let Cow::Owned(named) = skills::outward(&server, &template.uri_template) {
            template.uri_template = named;
        }
        present(
            &server,
            config.enable_prefix,
            &mut template.name,
            &mut template.title,
            &mut template.icons,
        );
        // Keep template ownership beside exact resource routes. Readers
        // resolve exact URIs first, then match these RFC 6570-shaped keys.
        // This makes a template advertised by Plug actually usable rather
        // than returning `resource not found` for every expansion.
        resource_routes
            .entry(template.uri_template.clone())
            .or_insert(server);
        resource_templates_all.push(template);
    }
    resource_templates_all.sort_by(|a, b| a.name.cmp(&b.name));

    let mut prompt_name_counts = HashMap::<String, usize>::new();
    for (_, prompt) in &prompts {
        *prompt_name_counts.entry(prompt.name.clone()).or_default() += 1;
    }
    let mut prompt_routes = HashMap::new();
    let mut prompts_all = Vec::new();
    for (server, mut prompt) in prompts {
        budget.admit(&server, &mut prompt.meta, "prompt");
        let own_name = present(
            &server,
            config.enable_prefix || prompt_name_counts[&prompt.name] > 1,
            &mut prompt.name,
            &mut prompt.title,
            &mut prompt.icons,
        );
        prompt_routes
            .entry(prompt.name.clone())
            .or_insert((server, own_name));
        prompts_all.push(prompt);
    }
    prompts_all.sort_by(|a, b| a.name.cmp(&b.name));

    let enabled = |mut tools: Vec<Tool>| {
        tools.retain(|tool| !is_disabled_tool(disabled_tools, &tool.name));
        Arc::new(tools)
    };
    RouterSnapshot {
        tools: ToolTable::new(tools),
        meta_tools_all: enabled(build_meta_tools()),
        legacy_meta_tools: enabled(build_legacy_meta_tools()),
        resources_all: Arc::new(resources_all),
        resource_templates_all: Arc::new(resource_templates_all),
        prompts_all: Arc::new(prompts_all),
        resource_routes,
        prompt_routes,
    }
}

/// The tools of `fetched`, named, described and in listing order.
fn build_tools(
    fetched: Vec<(String, Tool)>,
    servers: &HashMap<String, FetchedServer>,
    config: &RouterConfig,
    disabled_tools: &[String],
    budget: &mut CatalogMetadataBudget,
) -> Vec<RoutedTool> {
    let unknown = FetchedServer::default();
    // One lookup per server, not per tool: there are far fewer.
    let namings: HashMap<&str, ServerNaming> = servers
        .iter()
        .map(|(name, server)| (name.as_str(), server.naming(name)))
        .collect();
    let choices = fetched
        .iter()
        .map(|(server, tool)| match namings.get(server.as_str()) {
            Some(naming) => naming.choice(&tool.name),
            None => unknown.naming(server).choice(&tool.name),
        })
        .collect();
    let names =
        crate::tool_naming::listed_names(choices, config.enable_prefix, &config.prefix_delimiter);

    let mut taken: HashMap<String, String> = HashMap::new();
    let mut tools = Vec::new();
    for ((server, mut tool), named) in fetched.into_iter().zip(names) {
        budget.admit(&server, &mut tool.meta, "tool");
        // A tool switched off stays off when a second account changes its
        // name, or when the account that changed it is removed.
        if !disabled_tools.is_empty()
            && (is_disabled_tool(disabled_tools, &named.wire)
                || crate::tool_naming::other_names(&named.wire, &server, &config.prefix_delimiter)
                    .iter()
                    .any(|name| is_disabled_tool(disabled_tools, name)))
        {
            continue;
        }
        // One name, one tool. A second claim is dropped and said so rather
        // than sent to whichever server came last.
        if let Some(other) = taken.get(&named.wire) {
            tracing::error!(
                tool = %named.wire,
                kept = %other,
                dropped = %server,
                "two servers claim one tool name; the second is left out"
            );
            continue;
        }
        taken.insert(named.wire.clone(), server.clone());

        let declared = tool.annotations.clone();
        let inferred = crate::enrichment::normalize_annotations(&mut tool, &named.name);
        let own = std::mem::replace(&mut tool.name, Cow::Owned(named.wire));
        // Display titles follow the same disambiguation path as wire names.
        apply_canonical_tool_title(
            &mut tool,
            crate::tool_naming::generate_title(&named.prefix, &named.name),
        );
        tool.icons = normalized_icons_with_fallback(
            tool.icons.as_deref(),
            servers.get(&server).and_then(FetchedServer::icons),
        );
        strip_optional_fields(&mut tool, config.tool_description_max_chars);
        tools.push(RoutedTool {
            tool,
            behind: Some(ServerTool::new(server, own)),
            declared,
            inferred: Some(inferred),
        });
    }
    tools.sort_unstable_by(|a, b| priority_sort(&a.tool, &b.tool, &config.priority_tools));

    // Past the threshold Plug's search tool leads the list.
    if tools.len() >= config.tool_search_threshold
        && !is_disabled_tool(disabled_tools, PlugTool::SearchTools.name())
    {
        tools.insert(0, RoutedTool::plugs_own(PlugTool::SearchTools.definition()));
    }
    tools
}

impl RouterSnapshot {
    /// Which lists a client is served differ between `previous` and this
    /// snapshot, whatever surface the client lists tools through.
    pub(super) fn lists_changed_since(&self, previous: &Self) -> ListsChanged {
        ListsChanged {
            tools: self.tools.listing != previous.tools.listing
                || self.meta_tools_all != previous.meta_tools_all
                || self.legacy_meta_tools != previous.legacy_meta_tools,
            resources: self.resources_all != previous.resources_all
                || self.resource_templates_all != previous.resource_templates_all,
            prompts: self.prompts_all != previous.prompts_all,
        }
    }

    /// A catalog of `tools`, each on the server and under the server's own
    /// name `routes` gives for it. A route with no tool gets a bare one.
    #[cfg(test)]
    pub(crate) fn for_test(
        mut routes: HashMap<String, (String, String)>,
        tools: Vec<Tool>,
    ) -> Self {
        let mut routed = Vec::new();
        let mut add = |tool: Tool, (server, own): (String, String)| {
            routed.push(RoutedTool {
                behind: (server != INTERNAL_SERVER_ID).then(|| ServerTool::new(server, own)),
                declared: None,
                inferred: None,
                tool,
            });
        };
        for tool in tools {
            let route = routes
                .remove(tool.name.as_ref())
                .unwrap_or_else(|| ("fixture".to_string(), tool.name.to_string()));
            add(tool, route);
        }
        for (listed, route) in routes {
            add(Tool::new(listed, "", Arc::new(Default::default())), route);
        }
        Self {
            tools: ToolTable::new(routed),
            ..Self::default()
        }
    }
}
