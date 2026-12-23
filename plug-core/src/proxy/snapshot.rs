//! What Plug lists right now: every routed tool, resource and prompt, built
//! whole by a refresh and swapped in at once.

use super::*;
use crate::tool_naming::INTERNAL_SERVER_ID;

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
