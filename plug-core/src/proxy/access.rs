//! What each client may see and call.
//!
//! The owner writes rules against servers and tools; every question here is
//! asked of a resolved tool or a server, never of the name a caller typed.

use super::*;

/// What one client is kept from, in the form the request path reads.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ClientAccess {
    blocked_servers: HashSet<String>,
    /// A server, and a pattern over that server's own names for its tools.
    /// Patterns here and below are lowercased, as `is_disabled_tool` expects.
    blocked_tools: Vec<(String, String)>,
    /// Rules over the names Plug lists tools under.
    named_tools: Vec<String>,
    /// Whether the client gets only what the allow list names.
    only_allowed: bool,
    allowed_servers: HashSet<String>,
    /// A server, and that server's own name for a tool, lowercased.
    allowed_tools: Vec<(String, String)>,
    /// What stands between a prefix and a name in a listed name.
    delimiter: String,
}

impl ClientAccess {
    /// `None` when `settings` keep the client from nothing.
    fn new(settings: &crate::config::ClientSettings, delimiter: &str) -> Option<Self> {
        if settings.blocked_servers.is_empty()
            && settings.blocked_tools.is_empty()
            && !settings.has_allow_list()
        {
            return None;
        }
        let mut access = Self {
            blocked_servers: settings.blocked_servers.iter().cloned().collect(),
            blocked_tools: Vec::new(),
            named_tools: Vec::new(),
            only_allowed: settings.has_allow_list(),
            allowed_servers: settings.allowed_servers.iter().cloned().collect(),
            allowed_tools: settings
                .allowed_tools
                .iter()
                .map(|allowed| (allowed.server.clone(), allowed.tool.to_ascii_lowercase()))
                .collect(),
            delimiter: delimiter.to_string(),
        };
        for block in &settings.blocked_tools {
            match block {
                crate::config::ToolBlock::Of { server, tool } => access
                    .blocked_tools
                    .push((server.clone(), tool.to_ascii_lowercase())),
                crate::config::ToolBlock::Named(name) => {
                    access.named_tools.push(name.to_ascii_lowercase());
                }
            }
        }
        Some(access)
    }

    pub(super) fn permits(&self, tool: &RoutedTool) -> bool {
        match &tool.behind {
            Some(behind) => !self.keeps_from(&behind.server, Some(&behind.tool), tool.listed()),
            // Plug's own tools are how a client finds the rest. What they
            // hand back is filtered for the client, so only a rule that
            // names one keeps it from the client.
            None => !is_disabled_tool(&self.named_tools, tool.listed()),
        }
    }

    /// Whether the client may use what a call to `name` reaches. A rule that
    /// matches `name` as it was written holds too.
    pub(super) fn permits_name(&self, tools: &ToolTable, name: &str) -> bool {
        !is_disabled_tool(&self.named_tools, name)
            && tools.resolve(name).is_none_or(|tool| self.permits(tool))
    }

    fn blocks_any_tool(&self) -> bool {
        !self.blocked_tools.is_empty() || !self.named_tools.is_empty() || self.only_allowed
    }

    /// Whether any server is out of this client's reach. An allow list
    /// always leaves some out: the next one to be added, if no other.
    fn keeps_from_a_server(&self) -> bool {
        !self.blocked_servers.is_empty() || self.only_allowed
    }

    /// Whether the client gets nothing of `server`: it is blocked, or there
    /// is an allow list and neither it nor any tool of it is on the list.
    fn keeps_from_server(&self, server: &str) -> bool {
        self.blocked_servers.contains(server)
            || (self.only_allowed
                && !self.allowed_servers.contains(server)
                && !self.allowed_tools.iter().any(|(of, _)| of == server))
    }

    /// Whether the client gets what `server` has besides tools. A list that
    /// names single tools of a server gives those tools and nothing else.
    fn permits_all_of(&self, server: &str) -> bool {
        !self.keeps_from_server(server)
            && (!self.only_allowed || self.allowed_servers.contains(server))
    }

    /// The servers this client may reach, for telling when a change of rules
    /// moved one in or out.
    fn servers_in_reach(&self) -> (bool, Vec<String>, Vec<String>) {
        let mut blocked: Vec<String> = self.blocked_servers.iter().cloned().collect();
        blocked.sort();
        let mut allowed: Vec<String> = self
            .allowed_servers
            .iter()
            .cloned()
            .chain(self.allowed_tools.iter().map(|(server, _)| server.clone()))
            .collect();
        allowed.sort();
        allowed.dedup();
        (self.only_allowed, blocked, allowed)
    }

    /// Whether this client is kept from `tool` on `server`, which Plug lists
    /// or listed as `listed`.
    fn keeps_from(&self, server: &str, tool: Option<&str>, listed: &str) -> bool {
        if self.keeps_from_server(server) {
            return true;
        }
        // Only some of the server's tools are on the allow list. A result
        // whose tool is not known is not one of them.
        if self.only_allowed && !self.allowed_servers.contains(server) {
            let allowed = tool.is_some_and(|tool| {
                let tool = tool.to_ascii_lowercase();
                self.allowed_tools
                    .iter()
                    .any(|(of, name)| of == server && *name == tool)
            });
            if !allowed {
                return true;
            }
        }
        // Without the tool's name, any block on one of the server's tools
        // covers it.
        if self
            .blocked_tools
            .iter()
            .filter(|(blocked_server, _)| blocked_server == server)
            .any(|(_, pattern)| {
                tool.is_none_or(|tool| is_disabled_tool(std::slice::from_ref(pattern), tool))
            })
        {
            return true;
        }
        if self.named_tools.is_empty() {
            return false;
        }
        // A rule holds for the name the tool has, the name it has under the
        // other naming of its server, and each of those with the server's
        // own name for the tool in place of a renamed one.
        let mut names = vec![listed.to_string()];
        names.extend(crate::tool_naming::other_names(
            listed,
            server,
            &self.delimiter,
        ));
        if let Some(tool) = tool {
            let unrenamed: Vec<String> = names
                .iter()
                .filter_map(|name| name.split_once(&self.delimiter))
                .map(|(prefix, _)| format!("{prefix}{}{tool}", self.delimiter))
                .collect();
            names.extend(unrenamed);
        }
        names
            .iter()
            .any(|name| is_disabled_tool(&self.named_tools, name))
    }
}

impl ToolRouter {
    /// Take the owner's per-client blocks. Clients are told their tool list
    /// changed only when a block did, so a rename costs them nothing.
    pub fn set_client_access(
        &self,
        clients: &std::collections::BTreeMap<String, crate::config::ClientSettings>,
    ) {
        let next: HashMap<String, Arc<ClientAccess>> = clients
            .iter()
            .filter_map(|(key, settings)| {
                let access = ClientAccess::new(settings, &self.config.prefix_delimiter)?;
                Some((key.clone(), Arc::new(access)))
            })
            .collect();
        let current = self.client_access.load_full();
        if *current == next {
            return;
        }
        // A tool block touches the tool list only; a server going in or out
        // of reach also moves that server's resources and prompts.
        let server_blocks = |table: &HashMap<String, Arc<ClientAccess>>| {
            table
                .iter()
                .filter(|(_, access)| access.keeps_from_a_server())
                .map(|(key, access)| (key.clone(), access.servers_in_reach()))
                .collect::<HashMap<_, _>>()
        };
        let servers_changed = server_blocks(&current) != server_blocks(&next);
        self.client_access.store(Arc::new(next));
        self.publish_lists_changed(ListsChanged {
            tools: true,
            resources: servers_changed,
            prompts: servers_changed,
        });
    }

    /// What the client behind `client_key` is kept from. `None` when that is
    /// nothing: a request with no key is Plug's own and is never blocked,
    /// and a client the owner set no rule for gets everything.
    pub(super) fn access_of(&self, client_key: Option<&str>) -> Option<Arc<ClientAccess>> {
        self.client_access.load().get(client_key?).cloned()
    }

    /// Whether the client behind `client_key` is kept from any server, so the
    /// lists it is served need filtering at all.
    pub(crate) fn client_is_kept_from_a_server(&self, client_key: Option<&str>) -> bool {
        self.access_of(client_key)
            .is_some_and(|access| access.keeps_from_a_server())
    }

    /// Whether the client behind `client_key` may see and call `tool_name`.
    pub fn client_may_use_tool(&self, client_key: Option<&str>, tool_name: &str) -> bool {
        self.access_of(client_key)
            .is_none_or(|access| access.permits_name(&self.cache.load().tools, tool_name))
    }

    /// Whether the client behind `client_key` may read a result produced
    /// earlier by `tool` on `server`, listed then as `listed`. Asked of what
    /// was recorded with the result, not of today's tool list: the tool may
    /// have been renamed or its server removed since, and the block still
    /// holds. A result of unknown origin is kept from any client with a
    /// block, and one whose tool was not recorded from any client with a
    /// block on a tool of that server.
    pub fn client_may_read_result_of(
        &self,
        client_key: Option<&str>,
        server: Option<&str>,
        tool: Option<&str>,
        listed: &str,
    ) -> bool {
        let Some(access) = self.access_of(client_key) else {
            return true;
        };
        if !access.blocks_any_tool() && !access.keeps_from_a_server() {
            return true;
        }
        server.is_some_and(|server| !access.keeps_from(server, tool, listed))
    }

    /// Whether the client behind `client_key` may be sent what a watch of
    /// `tool` on `server` sees: it is kept from neither. An event carries
    /// the tool's result, so a block on the tool covers it.
    pub fn client_may_watch(&self, client_key: Option<&str>, server: &str, tool: &str) -> bool {
        let Some(access) = self.access_of(client_key) else {
            return true;
        };
        match self.cache.load().tools.resolve_own(server, tool) {
            Some(routed) => access.permits(routed),
            // Not listed now, so asked the way a kept result is, under each
            // name Plug could list it by.
            None => {
                let known = self.fetched_server(server);
                let choice = known.naming(server).choice(tool);
                [&choice.short, &choice.full].into_iter().all(|name| {
                    let listed = if self.config.enable_prefix {
                        crate::tool_naming::build_wire_name(
                            &choice.prefix,
                            name,
                            &self.config.prefix_delimiter,
                        )
                    } else {
                        name.clone()
                    };
                    !access.keeps_from(server, Some(tool), &listed)
                })
            }
        }
    }

    /// Whether the client behind `client_key` may see `server_id` at all.
    pub fn client_may_use_server(&self, client_key: Option<&str>, server_id: &str) -> bool {
        self.access_of(client_key)
            .is_none_or(|access| !access.keeps_from_server(server_id))
    }

    /// Whether the client behind `client_key` gets what `server_id` has
    /// besides tools: its resources and prompts.
    pub fn client_may_use_all_of_server(&self, client_key: Option<&str>, server_id: &str) -> bool {
        self.access_of(client_key)
            .is_none_or(|access| access.permits_all_of(server_id))
    }

    /// The `items` the client behind `client_key` may see: everything but
    /// what belongs to a server it is kept from.
    pub(super) fn visible<'a, T: Clone>(
        &self,
        client_key: Option<&str>,
        items: &'a Arc<Vec<T>>,
        server_of: impl Fn(&'a T) -> Option<&'a String>,
    ) -> Arc<Vec<T>> {
        let Some(access) = self
            .access_of(client_key)
            .filter(|access| access.keeps_from_a_server())
        else {
            return Arc::clone(items);
        };
        Arc::new(
            items
                .iter()
                .filter(|&item| server_of(item).is_none_or(|server| access.permits_all_of(server)))
                .cloned()
                .collect(),
        )
    }

    /// Whether the client behind `client_key` may be sent `notification`, by
    /// the rules as they stand now. Asked at every delivery on every path,
    /// so a block added while a client is connected applies to the next
    /// message. Word about a server's sign-in names the server and goes by
    /// that server's block. A log line does not say which server wrote it,
    /// so a client kept from any server gets none.
    pub fn client_may_be_told(
        &self,
        client_key: Option<&str>,
        notification: &ProtocolNotification,
    ) -> bool {
        match notification {
            ProtocolNotification::AuthStateChanged { server_id, .. }
            | ProtocolNotification::TokenRefreshExchanged { server_id } => {
                self.client_may_use_server(client_key, server_id)
            }
            ProtocolNotification::LoggingMessage { .. } => {
                !self.client_is_kept_from_a_server(client_key)
            }
            _ => true,
        }
    }

    pub(super) fn ensure_client_may_use_tool(
        &self,
        downstream: Option<&DownstreamCallContext>,
        tool_name: &str,
    ) -> Result<(), McpError> {
        let client_key = downstream.and_then(|context| context.client_key.as_deref());
        if self.client_may_use_tool(client_key, tool_name) {
            return Ok(());
        }
        // The same answer a tool that does not exist gets: a blocked client
        // learns nothing about what it is kept from.
        Err(tool_not_found(tool_name))
    }
}
