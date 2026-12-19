use super::*;
use crate::server::UpstreamServer;

impl super::ToolRouter {
    fn catalog_upstream(&self, server_id: &str) -> Result<Arc<UpstreamServer>, McpError> {
        self.server_manager.get_upstream(server_id).ok_or_else(|| {
            McpError::from(ProtocolError::ServerUnavailable {
                server_id: server_id.to_owned(),
            })
        })
    }

    // A restricted client must not be able to distinguish a forbidden
    // catalog entry from one that does not exist, even if its server is down.
    pub(super) fn resource_upstream(
        &self,
        uri: &str,
        client_key: Option<&str>,
    ) -> Result<(String, Arc<UpstreamServer>), McpError> {
        let server_id = resolve_resource_route(&self.cache.load().resource_routes, uri)
            .filter(|server_id| self.client_may_use_all_of_server(client_key, server_id))
            .ok_or_else(|| {
                McpError::from(ProtocolError::InvalidRequest {
                    detail: format!("resource not found: {uri}"),
                })
            })?;
        let upstream = self.catalog_upstream(&server_id)?;
        Ok((server_id, upstream))
    }

    fn prompt_upstream(
        &self,
        name: &str,
        client_key: Option<&str>,
    ) -> Result<(String, Arc<UpstreamServer>), McpError> {
        let (server_id, prompt_name) = self
            .cache
            .load()
            .prompt_routes
            .get(name)
            .filter(|(server_id, _)| self.client_may_use_all_of_server(client_key, server_id))
            .cloned()
            .ok_or_else(|| {
                McpError::from(ProtocolError::InvalidRequest {
                    detail: format!("prompt not found: {name}"),
                })
            })?;
        Ok((prompt_name, self.catalog_upstream(&server_id)?))
    }

    pub async fn read_resource(
        &self,
        uri: &str,
        client_key: Option<&str>,
    ) -> Result<ReadResourceResult, McpError> {
        if uri.starts_with("plug://artifact/") {
            // An artifact is a tool's result, so whoever is kept from the
            // tool is kept from it.
            if self
                .artifact_store
                .source(uri)
                .is_some_and(|(server, tool, listed)| {
                    !self.client_may_read_result_of(
                        client_key,
                        server.as_deref(),
                        tool.as_deref(),
                        &listed,
                    )
                })
            {
                return Err(McpError::from(ProtocolError::InvalidRequest {
                    detail: format!("artifact not found: {uri}"),
                }));
            }
            return self.artifact_store.read(uri);
        }

        let (server_id, upstream) = self.resource_upstream(uri, client_key)?;
        let mut result = self
            .bounded_request(
                &upstream,
                upstream
                    .client
                    .peer()
                    .read_resource(ReadResourceRequestParams::new(
                        skills::inward(&server_id, uri).into_owned(),
                    )),
            )
            .await?;
        admit_catalog_meta(&mut result.meta, "resource-read-result");
        for contents in &mut result.contents {
            skills::outward_contents(&server_id, contents);
            admit_resource_contents_meta(contents);
        }
        Ok(result)
    }

    pub(crate) async fn prompt_round(
        &self,
        mut params: GetPromptRequestParams,
        context: &DownstreamCallContext,
    ) -> Result<serde_json::Value, McpError> {
        let key = context.client_key.as_deref();
        let name = params.name.clone();
        let (resolved, generation) = self
            .continuation_registry
            .capture_with_global_generation(|| self.prompt_upstream(&name, key));
        let (original_name, upstream) = resolved?;
        if upstream.protocol_era != crate::protocol::ProtocolEra::Modern {
            if params.input_responses.is_some() || params.request_state.is_some() {
                return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                    .into_error(context.protocol_era));
            }
            return serde_json::to_value(self.get_prompt(&name, params.arguments, key).await?)
                .map_err(|e| McpError::internal_error(e.to_string(), None));
        }
        if continuations::exceeds_continuation_limits(
            params.request_state.as_deref(),
            params
                .input_responses
                .as_ref()
                .map_or(0, |responses| responses.len()),
            &params.input_responses,
        ) {
            return Err(McpError::invalid_params(
                "prompt input exceeds continuation limits",
                None,
            ));
        }
        let route = RouteIdentity {
            server_id: upstream.name.clone(),
            original_name: original_name.clone(),
            route_generation: generation,
            upstream_generation: upstream.generation(),
        };
        let lease = self.begin_round(
            context,
            route,
            continuations::canonical_request_digest("prompts/get", &name, &params.arguments),
            continuations::ContinuationKind::NativePromptRound,
            params.input_responses.as_ref(),
            &mut params.request_state,
        )?;
        params.name = original_name;
        params.meta = None;
        let mut options = PeerRequestOptions::default();
        if let Some(caps) = context.round_capabilities.as_deref() {
            options
                .meta
                .get_or_insert_with(Default::default)
                .set_client_capabilities(caps.clone());
        }
        let request = ClientRequest::GetPromptRequest(GetPromptRequest::new(params));
        let result = self
            .bounded_request(&upstream, async {
                upstream
                    .client
                    .peer()
                    .send_cancellable_request(request, options)
                    .await?
                    .await_response()
                    .await
            })
            .await?;
        context.ensure_principal_lifecycle_active()?;
        let (current, peer) = self.prompt_upstream(&name, key)?;
        if current != lease.route.original_name || !Arc::ptr_eq(&peer, &upstream) {
            return Err(crate::protocol::ProtocolOutcome::ExpiredContinuation
                .into_error(context.protocol_era));
        }
        let result = match result {
            ServerResult::InputRequiredResult(mut input) => {
                self.park_round(context, lease, &mut input)?;
                serde_json::to_value(input)
            }
            ServerResult::GetPromptResult(mut prompt) => {
                admit_catalog_meta(&mut prompt.meta, "prompt-result");
                for message in &mut prompt.messages {
                    admit_content_block_meta(&mut message.content);
                }
                serde_json::to_value(prompt)
            }
            _ => {
                return Err(McpError::internal_error(
                    "unexpected upstream prompt result",
                    None,
                ));
            }
        };
        result.map_err(|e| McpError::internal_error(e.to_string(), None))
    }

    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        client_key: Option<&str>,
    ) -> Result<GetPromptResult, McpError> {
        let (prompt_name, upstream) = self.prompt_upstream(name, client_key)?;
        let mut request = GetPromptRequestParams::new(prompt_name);
        if let Some(arguments) = arguments {
            request = request.with_arguments(arguments);
        }

        let mut result = self
            .bounded_request(&upstream, upstream.client.peer().get_prompt(request))
            .await?;
        admit_catalog_meta(&mut result.meta, "prompt-result");
        for message in &mut result.messages {
            admit_content_block_meta(&mut message.content);
        }
        Ok(result)
    }

    /// Forward a `completion/complete` request to the correct upstream server
    /// based on the reference type (prompt name or resource URI).
    pub async fn complete_request(
        &self,
        mut params: CompleteRequestParams,
        client_key: Option<&str>,
    ) -> Result<CompleteResult, McpError> {
        let upstream = match &params.r#ref {
            Reference::Prompt(prompt_ref) => {
                let (original_name, upstream) =
                    self.prompt_upstream(&prompt_ref.name, client_key)?;
                params.r#ref = Reference::for_prompt(original_name);
                upstream
            }
            Reference::Resource(resource_ref) => {
                let (server_id, upstream) =
                    self.resource_upstream(&resource_ref.uri, client_key)?;
                if let std::borrow::Cow::Owned(known) =
                    skills::inward(&server_id, &resource_ref.uri)
                {
                    params.r#ref = Reference::for_resource(known);
                }
                upstream
            }
            _ => {
                return Err(McpError::invalid_params(
                    "unsupported completion reference type",
                    None,
                ));
            }
        };
        let mut result = self
            .bounded_request(&upstream, upstream.client.peer().complete(params))
            .await?;
        admit_catalog_meta(&mut result.meta, "completion-result");
        Ok(result)
    }
}

/// The server a resource URI belongs to, for reading, completing and
/// subscribing alike: the server that lists it, else the one server whose
/// advertised template matches it, else for a skill the server its URI
/// names, else the one server that lists it under its own name.
pub(super) fn resolve_resource_route(
    routes: &std::collections::HashMap<String, String>,
    uri: &str,
) -> Option<String> {
    if let Some(server) = routes.get(uri) {
        return Some(server.clone());
    }
    template_route(routes, uri)
        .or_else(|| {
            // A skill's files need not be listed: its server's name in the
            // URI is the route.
            skills::named_server(uri)
                .filter(|server| routes.values().any(|listed| listed == server))
                .map(str::to_string)
        })
        .or_else(|| skills::only_server(routes, uri))
}

/// The one server whose advertised template matches `uri`. The matcher
/// implements the useful MCP subset of RFC 6570 without accepting
/// cross-server fallbacks: simple variables stay within one path segment,
/// while reserved (`+`) and fragment (`#`) expansions may contain slashes.
fn template_route(routes: &std::collections::HashMap<String, String>, uri: &str) -> Option<String> {
    let mut matches = routes
        .iter()
        .filter(|(template, _)| template.contains('{') && uri_template_matches(template, uri))
        .map(|(_, server)| server);
    let first = matches.next()?.clone();
    if matches.any(|server| server != &first) {
        return None;
    }
    Some(first)
}

fn uri_template_matches(template: &str, uri: &str) -> bool {
    let mut template_rest = template;
    let mut uri_rest = uri;

    while let Some(open) = template_rest.find('{') {
        let literal = &template_rest[..open];
        let Some(after_literal) = uri_rest.strip_prefix(literal) else {
            return false;
        };
        uri_rest = after_literal;

        let Some(close_offset) = template_rest[open + 1..].find('}') else {
            return false;
        };
        let close = open + 1 + close_offset;
        let expression = &template_rest[open + 1..close];
        if expression.is_empty() {
            return false;
        }
        template_rest = &template_rest[close + 1..];

        let next_literal_end = template_rest.find('{').unwrap_or(template_rest.len());
        let next_literal = &template_rest[..next_literal_end];
        let consumed = if next_literal.is_empty() {
            uri_rest.len()
        } else if let Some(index) = uri_rest.find(next_literal) {
            index
        } else {
            return false;
        };
        let value = &uri_rest[..consumed];
        if value.is_empty() {
            return false;
        }

        let operator = expression.as_bytes()[0] as char;
        if !matches!(operator, '+' | '#') && value.contains('/') {
            return false;
        }
        uri_rest = &uri_rest[consumed..];
    }

    uri_rest == template_rest
}

#[cfg(test)]
mod resource_template_route_tests {
    use super::*;

    #[test]
    fn resolves_concrete_uri_from_advertised_template() {
        let routes = std::collections::HashMap::from([(
            "test://template/{id}/data".to_string(),
            "fixture".to_string(),
        )]);

        assert_eq!(
            resolve_resource_route(&routes, "test://template/123/data").as_deref(),
            Some("fixture")
        );
        assert!(resolve_resource_route(&routes, "test://template/a/b/data").is_none());
    }

    #[test]
    fn rejects_ambiguous_template_owners() {
        let routes = std::collections::HashMap::from([
            ("test://{id}/data".to_string(), "one".to_string()),
            ("test://{name}/data".to_string(), "two".to_string()),
        ]);

        assert!(resolve_resource_route(&routes, "test://123/data").is_none());
    }
}
