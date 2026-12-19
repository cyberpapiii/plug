use super::*;

/// Retained extension metadata from one upstream across one catalog refresh.
/// Descriptor schemas and ordinary fields are not counted or limited here.
pub(crate) const MAX_CATALOG_METADATA_BYTES_PER_UPSTREAM: usize = 256 * 1024;

/// One refresh-local budget shared by tools, resources, templates, and prompts.
/// Once an upstream exhausts its budget, all later descriptor metadata from
/// that upstream is dropped while the descriptors themselves remain intact.
#[derive(Default)]
pub(crate) struct CatalogMetadataBudget {
    retained_bytes: HashMap<String, usize>,
    exhausted_servers: HashSet<String>,
}

impl CatalogMetadataBudget {
    pub(crate) fn admit(
        &mut self,
        server_name: &str,
        meta: &mut Option<MetaObject>,
        surface: &'static str,
    ) {
        if self.exhausted_servers.contains(server_name) {
            *meta = None;
            return;
        }

        let envelope = match crate::types::ExtensionEnvelope::from_peer_catalog_meta(meta.as_ref())
        {
            Ok(envelope) => envelope,
            Err(error) => {
                *meta = None;
                tracing::warn!(
                    surface,
                    reason = %error,
                    "discarded unsafe peer extension metadata"
                );
                return;
            }
        };
        let encoded_bytes = envelope.encoded_bytes();
        let admitted = envelope.into_meta();
        if admitted.is_none() {
            *meta = None;
            return;
        }

        let retained = self
            .retained_bytes
            .entry(server_name.to_string())
            .or_default();
        if encoded_bytes > MAX_CATALOG_METADATA_BYTES_PER_UPSTREAM.saturating_sub(*retained) {
            *meta = None;
            if self.exhausted_servers.insert(server_name.to_string()) {
                tracing::warn!(
                    server = %server_name,
                    retained_metadata_limit_bytes = MAX_CATALOG_METADATA_BYTES_PER_UPSTREAM,
                    "catalog extension metadata budget exhausted; discarding later metadata"
                );
            }
            return;
        }

        *retained += encoded_bytes;
        *meta = admitted;
    }
}

/// Apply the shared peer-extension policy before a catalog descriptor is
/// cloned into Plug's cache. Invalid peer metadata is dropped as one unit;
/// neither keys nor values are included in diagnostics.
pub(crate) fn admit_catalog_meta(meta: &mut Option<MetaObject>, surface: &'static str) {
    match crate::types::ExtensionEnvelope::from_peer_catalog_meta(meta.as_ref()) {
        Ok(envelope) => *meta = envelope.into_meta(),
        Err(error) => {
            *meta = None;
            tracing::warn!(surface, reason = %error, "discarded unsafe peer extension metadata");
        }
    }
}

pub(crate) fn admit_resource_contents_meta(contents: &mut ResourceContents) {
    match contents {
        ResourceContents::TextResourceContents { meta, .. }
        | ResourceContents::BlobResourceContents { meta, .. } => {
            admit_catalog_meta(meta, "resource-content");
        }
        // RMCP marks this enum non-exhaustive; a future variant must add an
        // explicit metadata arm before that RMCP version is adopted.
        _ => {}
    }
}

pub(crate) fn admit_content_block_meta(content: &mut ContentBlock) {
    match content {
        ContentBlock::Text(content) => admit_catalog_meta(&mut content.meta, "text-content"),
        ContentBlock::Image(content) => admit_catalog_meta(&mut content.meta, "image-content"),
        ContentBlock::Audio(content) => admit_catalog_meta(&mut content.meta, "audio-content"),
        ContentBlock::Resource(content) => {
            admit_catalog_meta(&mut content.meta, "embedded-resource");
            admit_resource_contents_meta(&mut content.resource);
        }
        ContentBlock::ResourceLink(resource) => {
            admit_catalog_meta(&mut resource.meta, "resource-link");
        }
        // See the ResourceContents note above. Current RMCP variants are all
        // covered explicitly.
        _ => {}
    }
}

pub(crate) fn admit_tool_result_meta(result: &mut CallToolResult) {
    admit_catalog_meta(&mut result.meta, "tool-result");
    for content in &mut result.content {
        admit_content_block_meta(content);
    }
}

pub(crate) fn strip_optional_fields(tool: &mut Tool, max_desc_chars: Option<usize>) {
    if let Some(ref desc) = tool.description {
        let sanitized = sanitize_description(desc);
        let final_desc = if let Some(max) = max_desc_chars {
            sanitized.chars().take(max).collect()
        } else {
            sanitized
        };
        tool.description = Some(Cow::Owned(final_desc));
    }
}

pub(crate) fn apply_canonical_tool_title(tool: &mut Tool, title: String) {
    tool.title = Some(title.clone());
    let annotations = tool.annotations.get_or_insert_with(Default::default);
    annotations.title = Some(title);
}

pub(crate) fn normalized_icons_with_fallback(
    item_icons: Option<&[Icon]>,
    fallback_icons: Option<Vec<Icon>>,
) -> Option<Vec<Icon>> {
    match item_icons {
        Some([]) | None => fallback_icons
            .map(https_only_icons)
            .filter(|icons| !icons.is_empty()),
        Some(icons) => crate::icons::normalize_icons(Some(icons)),
    }
}

pub(crate) fn https_only_icons(icons: Vec<Icon>) -> Vec<Icon> {
    icons
        .into_iter()
        .filter(|icon| icon.src.to_ascii_lowercase().starts_with("https://"))
        .collect()
}

pub(crate) fn sanitize_description(desc: &str) -> String {
    desc.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        .collect()
}

/// Priority tools first, in `priority_tools` order, then alphabetical.
pub(crate) fn priority_sort(a: &Tool, b: &Tool, priority_tools: &[String]) -> std::cmp::Ordering {
    let a_priority = priority_tools
        .iter()
        .position(|p| a.name.contains(p.as_str()));
    let b_priority = priority_tools
        .iter()
        .position(|p| b.name.contains(p.as_str()));

    match (a_priority, b_priority) {
        (Some(a_idx), Some(b_idx)) => a_idx
            .cmp(&b_idx)
            .then_with(|| a.name.as_ref().cmp(b.name.as_ref())),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.name.as_ref().cmp(b.name.as_ref()),
    }
}

/// Items in one page of a list Plug answers. Claude Desktop's remote
/// connector ignores `nextCursor`, so it sees only the first page: every
/// tool has to fit on it.
pub(crate) const PAGE_SIZE: usize = 500;

/// The page of `items` that `request`'s cursor points at, built by `build`.
///
/// A cursor past the end, left by items that went away between pages, is
/// the last page. One Plug never gave out is refused: answering it with the
/// first page again would loop a client that follows it.
pub(crate) fn paginated_result<T: Clone, R>(
    method: &str,
    items: &[T],
    request: Option<PaginatedRequestParams>,
    build: impl FnOnce(Vec<T>, Option<String>) -> R,
) -> Result<R, McpError> {
    let start = match request.and_then(|params| params.cursor) {
        None => 0,
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| {
                McpError::invalid_params(format!("unknown {method} cursor: {cursor}"), None)
            })?
            .min(items.len()),
    };
    let end = usize::min(start + PAGE_SIZE, items.len());
    let next_cursor = (end < items.len()).then(|| end.to_string());

    Ok(build(items[start..end].to_vec(), next_cursor))
}

/// Cache directives for Plug's synthesized multi-upstream catalog pages.
///
/// Modern MCP requires `ttlMs` and `cacheScope` on cacheable complete list
/// results. Plug's merged view is not a pass-through of any single upstream
/// page, so it must not advertise a longer TTL or a public scope. `ttl_ms = 0`
/// means clients must revalidate; `private` keeps principal-filtered catalogs
/// out of shared caches. Legacy responses strip these fields in
/// [`crate::protocol::rewrite_legacy_result`].
pub(crate) const SYNTHESIZED_CATALOG_TTL_MS: u64 = 0;

pub(crate) fn synthesized_catalog_cache_scope() -> rmcp::model::CacheScope {
    rmcp::model::CacheScope::Private
}

pub(crate) fn detect_tool_definition_drift(
    previous: &HashMap<String, u64>,
    current: &HashMap<String, u64>,
) -> Vec<String> {
    let mut drifted = current
        .iter()
        .filter_map(|(tool_name, fingerprint)| {
            previous
                .get(tool_name)
                .filter(|previous_fingerprint| *previous_fingerprint != fingerprint)
                .map(|_| tool_name.clone())
        })
        .collect::<Vec<_>>();
    drifted.sort();
    drifted
}

pub(crate) fn fingerprint_tool_definition(tool: &Tool) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tool.name.hash(&mut hasher);
    tool.description.as_deref().unwrap_or("").hash(&mut hasher);
    tool.title.as_deref().unwrap_or("").hash(&mut hasher);
    hasher.write(&serde_json::to_vec(&tool.input_schema).expect("tool input schema serializes"));
    hasher.write(&serde_json::to_vec(&tool.annotations).expect("tool annotations serialize"));
    hasher.finish()
}

/// A tool Plug serves itself rather than routing to a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlugTool {
    ListServers,
    ListTools,
    SearchTools,
    InvokeTool,
}

impl PlugTool {
    /// Every Plug tool, which is also the legacy meta-tool surface.
    pub(crate) const ALL: [Self; 4] = [
        Self::ListServers,
        Self::ListTools,
        Self::SearchTools,
        Self::InvokeTool,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ListServers => "plug__list_servers",
            Self::ListTools => "plug__list_tools",
            Self::SearchTools => "plug__search_tools",
            Self::InvokeTool => "plug__invoke_tool",
        }
    }

    /// The Plug tool `tool_name` names, in any case: models drift in how
    /// they case a tool's name.
    pub(crate) fn named(tool_name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|tool| tool.name().eq_ignore_ascii_case(tool_name))
    }

    pub(crate) fn definition(self) -> Tool {
        match self {
            Self::ListServers => build_list_servers_meta_tool(),
            Self::ListTools => build_list_tools_meta_tool(),
            Self::SearchTools => build_search_tools_meta_tool(),
            Self::InvokeTool => build_invoke_tool_meta_tool(),
        }
    }
}

pub(crate) fn tokenize_search_query(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

pub(crate) fn normalize_search_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A tool's searchable fields, already passed through
/// [`normalize_search_text`].
pub(crate) struct NormalizedToolText {
    name: String,
    title: String,
    server: String,
    description: String,
}

impl NormalizedToolText {
    pub(crate) fn new(tool: &Tool, server_id: &str) -> Self {
        Self {
            name: normalize_search_text(tool.name.as_ref()),
            title: normalize_search_text(tool.title.as_deref().unwrap_or("")),
            server: normalize_search_text(server_id),
            description: normalize_search_text(tool.description.as_deref().unwrap_or("")),
        }
    }
}

pub(crate) struct ToolSearchEntry {
    pub(crate) server_id: String,
    pub(crate) tool_name: String,
    pub(crate) text: NormalizedToolText,
}

/// Normalized search text for every searchable tool in one
/// [`RouterSnapshot`], in `tools_all` order. Built once per snapshot so a
/// search does not re-normalize the whole catalog.
pub(crate) struct ToolSearchIndex {
    /// Identifies the snapshot this index was built from. The `Weak` keeps
    /// the allocation (not the snapshot) alive, so a later snapshot cannot
    /// reuse the address while this index exists.
    snapshot: Weak<RouterSnapshot>,
    pub(crate) entries: Vec<ToolSearchEntry>,
}

impl ToolSearchIndex {
    pub(crate) fn build(snapshot: &Arc<RouterSnapshot>) -> Self {
        let entries = snapshot
            .tools_all
            .iter()
            .filter_map(|tool| {
                let (server_id, _) = snapshot.routes.get(tool.name.as_ref())?;
                if server_id == crate::tool_naming::INTERNAL_SERVER_ID {
                    return None;
                }
                Some(ToolSearchEntry {
                    server_id: server_id.clone(),
                    tool_name: tool.name.to_string(),
                    text: NormalizedToolText::new(tool, server_id),
                })
            })
            .collect();
        Self {
            snapshot: Arc::downgrade(snapshot),
            entries,
        }
    }

    pub(crate) fn is_for(&self, snapshot: &Arc<RouterSnapshot>) -> bool {
        std::ptr::eq(self.snapshot.as_ptr(), Arc::as_ptr(snapshot))
    }
}

#[cfg(test)]
pub(crate) fn score_tool_match(
    tool: &Tool,
    server_id: &str,
    query_phrase: &str,
    tokens: &[String],
) -> Option<i64> {
    score_normalized_match(
        &NormalizedToolText::new(tool, server_id),
        query_phrase,
        tokens,
    )
}

pub(crate) fn score_normalized_match(
    text: &NormalizedToolText,
    query_phrase: &str,
    tokens: &[String],
) -> Option<i64> {
    let NormalizedToolText {
        name,
        title,
        server,
        description,
    } = text;
    let mut score = 0i64;
    let mut all_tokens_matched = true;

    if name.contains(query_phrase) {
        score += 120;
    }
    if title.contains(query_phrase) {
        score += 100;
    }
    if description.contains(query_phrase) {
        score += 60;
    }

    for token in tokens {
        let mut token_matched = false;
        if name.contains(token) {
            score += 40;
            token_matched = true;
        }
        if title.contains(token) {
            score += 30;
            token_matched = true;
        }
        if server.contains(token) {
            score += 25;
            token_matched = true;
        }
        if description.contains(token) {
            score += 10;
            token_matched = true;
        }
        all_tokens_matched &= token_matched;
    }

    if all_tokens_matched {
        score += 50;
    }

    (score > 0).then_some(score)
}

pub(crate) fn build_meta_tools() -> Vec<Tool> {
    vec![PlugTool::SearchTools.definition()]
}

pub(crate) fn build_legacy_meta_tools() -> Vec<Tool> {
    PlugTool::ALL.map(PlugTool::definition).to_vec()
}

fn build_list_servers_meta_tool() -> Tool {
    Tool::new(
        Cow::Borrowed(PlugTool::ListServers.name()),
        Cow::Borrowed("List upstream server IDs, health, and current routed tool counts."),
        Arc::new(serde_json::Map::new()),
    )
}

fn build_list_tools_meta_tool() -> Tool {
    Tool::new(
        Cow::Borrowed(PlugTool::ListTools.name()),
        Cow::Borrowed(
            "List routed tools hidden behind legacy meta-tool mode, optionally filtered by server or query.",
        ),
        Arc::new(
            serde_json::json!({
                "type": "object",
                "properties": {
                    "server_id": {
                        "type": "string",
                        "description": "Optional upstream server ID filter"
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional substring filter on tool name or description"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum tools to return (default: 25)"
                    }
                }
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
    )
}

fn build_search_tools_meta_tool() -> Tool {
    Tool::new(
        Cow::Borrowed(PlugTool::SearchTools.name()),
        Cow::Borrowed(
            "Search hidden routed tools by name or description, load the matches into this session, then call the chosen real tool directly.",
        ),
        Arc::new(
            serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query for tool name or description"
                    },
                    "server_id": {"type":"string","minLength":1,"description":"Restrict discovery to one exact server ID."},
                    "additional_queries": {"type":"array","maxItems":3,"items":{"type":"string","maxLength":256,"minLength":1},"description":"Load related tools in one search. Queries share the limit in round-robin order."},
                    "include_schemas": {
                        "type": "boolean",
                        "description": "Include full definitions if your client cannot refresh tools/list after loading."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10,
                        "description": "Maximum tools to load (default: 5)"
                    }
                },
                "required": ["query"]
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
    )
}

fn build_invoke_tool_meta_tool() -> Tool {
    Tool::new(
        Cow::Borrowed(PlugTool::InvokeTool.name()),
        Cow::Borrowed(
            "Invoke a specific routed tool by prefixed name and return the raw upstream result. Legacy meta-tool mode only.",
        ),
        Arc::new(
            serde_json::json!({
                "type": "object",
                "properties": {
                    "tool_name": {
                        "type": "string",
                        "description": "Exact prefixed tool name to invoke"
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Arguments object to forward to the target tool"
                    }
                },
                "required": ["tool_name"]
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
    )
}

impl super::ToolRouter {
    pub fn list_tools_page_for_client_session(
        &self,
        client_type: ClientType,
        session_key: Option<&str>,
        client_key: Option<&str>,
        request: Option<PaginatedRequestParams>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = self.list_tools_for_client_session(client_type, session_key, client_key);
        Self::tool_page(&tools, request)
    }

    pub(crate) fn server_tool_page(
        &self,
        server: &str,
        key: Option<&str>,
        request: Option<PaginatedRequestParams>,
    ) -> Result<ListToolsResult, McpError> {
        let snapshot = self.cache.load_full();
        let access = self.client_access.load_full();
        let policy = key.and_then(|key| access.get(key));
        let tools: Vec<_> = snapshot
            .tools_by_server
            .get(server)
            .into_iter()
            .flatten()
            .filter_map(|&index| {
                let tool = &snapshot.tools_all[index];
                let (_, original) = snapshot.routes.get(tool.name.as_ref())?;
                if policy.is_some_and(|p| {
                    !p.permits_tool(&snapshot, &tool.name, &self.config.prefix_delimiter)
                }) {
                    return None;
                }
                let mut tool = tool.clone();
                tool.name = original.to_string().into();
                Some(tool)
            })
            .collect();
        Self::tool_page(&tools, request)
    }

    fn tool_page(
        tools: &[Tool],
        mut request: Option<PaginatedRequestParams>,
    ) -> Result<ListToolsResult, McpError> {
        let revision = || {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            for tool in tools.iter() {
                tool.name.hash(&mut hash);
            }
            format!("{:016x}", hash.finish())
        };
        if let Some(cursor) = request.as_mut().and_then(|p| p.cursor.as_mut())
            && let Some((offset, version)) = cursor.split_once('.')
        {
            if version != revision() {
                return Err(McpError::invalid_params(
                    "tool catalog changed, restart tools/list",
                    None,
                ));
            }
            *cursor = offset.to_owned();
        }
        paginated_result("tools/list", tools, request, |tools, next_cursor| {
            let next_cursor = next_cursor.map(|offset| format!("{offset}.{}", revision()));
            ListToolsResult {
                meta: None,
                next_cursor,
                tools,
                ttl_ms: Some(SYNTHESIZED_CATALOG_TTL_MS),
                cache_scope: Some(synthesized_catalog_cache_scope()),
                ..Default::default()
            }
        })
    }

    /// The server a call to `name` goes to.
    pub fn server_for_tool(&self, name: &str) -> Option<String> {
        self.cache
            .load()
            .resolve_route(name)
            .map(|(server, _)| server.clone())
    }

    /// List all tools with their source server IDs and operator risk metadata.
    pub fn list_all_tools_with_risk(&self) -> Vec<(String, Tool, ToolRisk)> {
        let snapshot = self.cache.load();
        let mut result = Vec::new();
        for tool in snapshot.tools_all.iter() {
            let server_id = snapshot
                .routes
                .get(tool.name.as_ref())
                .map(|(s, _)| s.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let risk = snapshot
                .tool_risk_inventory
                .get(tool.name.as_ref())
                .cloned()
                .unwrap_or_else(|| ToolRisk {
                    upstream_declared: None,
                    plug_inferred: tool.annotations.clone(),
                    effective: tool.annotations.clone(),
                });

            result.push((server_id, tool.clone(), risk));
        }
        result
    }

    pub fn supports_tasks_for_client(&self, client_type: ClientType) -> bool {
        matches!(
            self.config.lazy_surface_for_client(client_type),
            LazyToolSurface::Standard | LazyToolSurface::Native
        ) && !self.cache.load().tools_all.is_empty()
    }

    pub fn synthesized_capabilities_for_client(
        &self,
        client_type: ClientType,
    ) -> ServerCapabilities {
        self.capabilities_for_view(client_type, None)
    }

    pub(crate) fn capabilities_for_view(
        &self,
        client_type: ClientType,
        key: Option<&str>,
    ) -> ServerCapabilities {
        let upstreams = self.server_manager.healthy_upstreams();
        let upstream_caps: Vec<_> = upstreams
            .iter()
            .filter(|(name, _)| self.client_may_use_all_of_server(key, name))
            .map(|(_, server)| &server.capabilities)
            .collect();

        let mut capabilities = ServerCapabilities::default();

        if matches!(
            self.config.lazy_surface_for_client(client_type),
            LazyToolSurface::Bridge | LazyToolSurface::LegacyMeta
        ) || !self
            .list_tools_for_client_session(client_type, None, key)
            .is_empty()
            || upstream_caps.iter().any(|caps| caps.tools.is_some())
        {
            let mut tools = ToolsCapability::default();
            tools.list_changed = Some(true);
            capabilities.tools = Some(tools);
        }
        if upstream_caps.iter().any(|caps| caps.resources.is_some()) {
            let any_subscribe = upstream_caps.iter().any(|caps| {
                caps.resources
                    .as_ref()
                    .and_then(|r| r.subscribe)
                    .unwrap_or(false)
            });
            let mut resources = ResourcesCapability::default();
            resources.subscribe = if any_subscribe { Some(true) } else { None };
            resources.list_changed = Some(true);
            capabilities.resources = Some(resources);
        }
        if upstream_caps.iter().any(|caps| caps.prompts.is_some()) {
            let mut prompts = PromptsCapability::default();
            prompts.list_changed = Some(true);
            capabilities.prompts = Some(prompts);
        }
        if upstream_caps.iter().any(|caps| caps.completions.is_some()) {
            capabilities.completions = Some(serde_json::Map::new());
        }
        if upstream_caps.iter().any(|caps| caps.logging.is_some()) {
            capabilities.logging = Some(serde_json::Map::new());
        }
        if capabilities.tools.is_some() && self.supports_tasks_for_client(client_type) {
            capabilities
                .experimental
                .get_or_insert_with(Default::default)
                .insert(
                    crate::protocol::LEGACY_TASKS_CAPABILITY_KEY.to_string(),
                    serde_json::Map::new(),
                );
        }

        capabilities
    }

    /// The tools a client of `client_type` sees, with no per-client blocks
    /// applied.
    pub fn list_tools_for_client(&self, client_type: ClientType) -> Arc<Vec<Tool>> {
        self.list_tools_for_client_session(client_type, None, None)
    }

    /// The tools one client sees. `client_key` says whose per-client blocks
    /// apply; every caller has to say, so no listing path can forget them.
    pub fn list_tools_for_client_session(
        &self,
        client_type: ClientType,
        session_key: Option<&str>,
        client_key: Option<&str>,
    ) -> Arc<Vec<Tool>> {
        let snapshot = self.cache.load();
        let (tools, limit) = match self.config.lazy_surface_for_client(client_type) {
            LazyToolSurface::Bridge => (self.bridge_visible_tools(&snapshot, session_key), None),
            LazyToolSurface::LegacyMeta => (Arc::clone(&snapshot.legacy_meta_tools), None),
            _ => (
                Arc::clone(&snapshot.tools_all),
                self.config
                    .tool_filter_enabled
                    .then(|| client_type.tool_limit())
                    .flatten(),
            ),
        };
        let access = self.client_access.load();
        let policy = client_key.and_then(|key| access.get(key));
        let limit = limit.unwrap_or(usize::MAX);
        if policy.is_none() && tools.len() <= limit {
            return tools;
        }
        // Select from one snapshot, before applying the host's tool cap.
        Arc::new(
            tools
                .iter()
                .filter(|tool| {
                    policy.is_none_or(|rules| {
                        rules.permits_tool(&snapshot, &tool.name, &self.config.prefix_delimiter)
                    })
                })
                .take(limit)
                .cloned()
                .collect(),
        )
    }

    fn bridge_visible_tools(
        &self,
        snapshot: &RouterSnapshot,
        session_key: Option<&str>,
    ) -> Arc<Vec<Tool>> {
        let mut tools = (*snapshot.meta_tools_all).clone();
        let Some(session_key) = session_key else {
            return Arc::new(tools);
        };
        let Some(loaded) = self.lazy_working_sets.get(session_key) else {
            return Arc::new(tools);
        };
        let mut loaded_names = loaded.value().iter().cloned().collect::<Vec<_>>();
        drop(loaded);
        // LRU order controls eviction only. Keep the visible prompt stable.
        loaded_names.sort_unstable();

        for loaded_name in loaded_names {
            if let Some(tool) = snapshot.tool_by_name(&loaded_name) {
                tools.push(tool.clone());
            }
        }
        Arc::new(tools)
    }

    /// Number of resource URIs with at least one active downstream subscriber.
    /// Read-side observability; also lets tests assert that a degraded upstream's
    /// subscriptions survive a catalog refresh rather than being pruned.
    ///
    /// Counts tracked URIs regardless of transition state (Pending/Active/
    /// Draining).
    pub fn active_subscription_count(&self) -> usize {
        self.resource_subscriptions.len()
    }

    /// The resources the client behind `client_key` may see: everything but
    /// what belongs to a server it is kept from.
    pub fn list_resources_for_client(&self, client_key: Option<&str>) -> Arc<Vec<Resource>> {
        let snapshot = self.cache.load();
        if !self.client_is_kept_from_a_server(client_key) {
            return Arc::clone(&snapshot.resources_all);
        }
        Arc::new(
            snapshot
                .resources_all
                .iter()
                .filter(|resource| {
                    snapshot
                        .resource_routes
                        .get(&resource.uri)
                        .is_none_or(|server_id| {
                            self.client_may_use_all_of_server(client_key, server_id)
                        })
                })
                .cloned()
                .collect(),
        )
    }

    pub fn list_resources_page(
        &self,
        request: Option<PaginatedRequestParams>,
        client_key: Option<&str>,
    ) -> Result<ListResourcesResult, McpError> {
        let resources = self.list_resources_for_client(client_key);
        paginated_result(
            "resources/list",
            &resources,
            request,
            |resources, next_cursor| ListResourcesResult {
                meta: None,
                next_cursor,
                resources,
                ttl_ms: Some(SYNTHESIZED_CATALOG_TTL_MS),
                cache_scope: Some(synthesized_catalog_cache_scope()),
                ..Default::default()
            },
        )
    }

    pub fn list_resource_templates_for_client(
        &self,
        client_key: Option<&str>,
    ) -> Arc<Vec<ResourceTemplate>> {
        let snapshot = self.cache.load();
        if !self.client_is_kept_from_a_server(client_key) {
            return Arc::clone(&snapshot.resource_templates_all);
        }
        Arc::new(
            snapshot
                .resource_templates_all
                .iter()
                .filter(|template| {
                    snapshot
                        .resource_routes
                        .get(&template.uri_template)
                        .is_none_or(|server_id| {
                            self.client_may_use_all_of_server(client_key, server_id)
                        })
                })
                .cloned()
                .collect(),
        )
    }

    pub fn list_resource_templates_page(
        &self,
        request: Option<PaginatedRequestParams>,
        client_key: Option<&str>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let resource_templates = self.list_resource_templates_for_client(client_key);
        paginated_result(
            "resources/templates/list",
            &resource_templates,
            request,
            |resource_templates, next_cursor| ListResourceTemplatesResult {
                meta: None,
                next_cursor,
                resource_templates,
                ttl_ms: Some(SYNTHESIZED_CATALOG_TTL_MS),
                cache_scope: Some(synthesized_catalog_cache_scope()),
                ..Default::default()
            },
        )
    }

    pub fn list_prompts_for_client(&self, client_key: Option<&str>) -> Arc<Vec<Prompt>> {
        let snapshot = self.cache.load();
        if !self.client_is_kept_from_a_server(client_key) {
            return Arc::clone(&snapshot.prompts_all);
        }
        Arc::new(
            snapshot
                .prompts_all
                .iter()
                .filter(|prompt| {
                    snapshot
                        .prompt_routes
                        .get(prompt.name.as_str())
                        .is_none_or(|(server_id, _)| {
                            self.client_may_use_all_of_server(client_key, server_id)
                        })
                })
                .cloned()
                .collect(),
        )
    }

    pub fn list_prompts_page(
        &self,
        request: Option<PaginatedRequestParams>,
        client_key: Option<&str>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = self.list_prompts_for_client(client_key);
        paginated_result("prompts/list", &prompts, request, |prompts, next_cursor| {
            ListPromptsResult {
                meta: None,
                next_cursor,
                prompts,
                ttl_ms: Some(SYNTHESIZED_CATALOG_TTL_MS),
                cache_scope: Some(synthesized_catalog_cache_scope()),
                ..Default::default()
            }
        })
    }
}

#[cfg(test)]
mod metadata_budget_tests {
    use super::*;
    use crate::test_log::EventCapture;

    fn large_valid_meta(key: &str, value_prefix: &str) -> MetaObject {
        let value = format!("{value_prefix}{}", "x".repeat(15 * 1024));
        MetaObject::from(
            serde_json::json!({(key): value})
                .as_object()
                .expect("metadata object")
                .clone(),
        )
    }

    #[test]
    fn aggregate_catalog_metadata_budget_keeps_descriptors_and_logs_no_peer_data() {
        const PEER_KEY: &str = "attacker.example/never-log-this-key";
        const PEER_VALUE: &str = "metadata-value-must-not-leak-";
        let capture = EventCapture::default();

        let descriptors = tracing::subscriber::with_default(capture.clone(), || {
            let mut budget = CatalogMetadataBudget::default();
            let mut descriptors = (0..40)
                .map(|id| {
                    let mut meta = Some(large_valid_meta(PEER_KEY, PEER_VALUE));
                    let surface = match id % 4 {
                        0 => "tool",
                        1 => "resource",
                        2 => "resource-template",
                        _ => "prompt",
                    };
                    budget.admit("untrusted-upstream", &mut meta, surface);
                    (id, meta)
                })
                .collect::<Vec<_>>();
            let mut independent_meta = Some(large_valid_meta(PEER_KEY, PEER_VALUE));
            budget.admit("independent-upstream", &mut independent_meta, "tool");
            descriptors.push((40, independent_meta));
            descriptors
        });

        assert_eq!(
            descriptors.len(),
            41,
            "metadata must not remove descriptors"
        );
        assert!(
            descriptors.last().is_some_and(|(_, meta)| meta.is_some()),
            "one upstream exhausting its budget must not consume another upstream's budget"
        );
        assert!(descriptors.iter().any(|(_, meta)| meta.is_some()));
        assert!(descriptors.iter().any(|(_, meta)| meta.is_none()));

        let retained_bytes = descriptors
            .iter()
            .filter(|(id, _)| *id < 40)
            .filter_map(|(_, meta)| meta.as_ref())
            .map(|meta| {
                serde_json::to_vec(meta)
                    .expect("retained metadata serializes")
                    .len()
            })
            .sum::<usize>();
        assert!(retained_bytes <= MAX_CATALOG_METADATA_BYTES_PER_UPSTREAM);

        let diagnostics = capture.text();
        assert_eq!(
            diagnostics
                .matches("catalog extension metadata budget exhausted")
                .count(),
            1,
            "budget warning must be emitted at most once per upstream and refresh"
        );
        assert!(!diagnostics.contains(PEER_KEY));
        assert!(!diagnostics.contains(PEER_VALUE));
    }
}
