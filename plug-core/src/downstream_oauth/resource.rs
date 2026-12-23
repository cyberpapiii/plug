use super::{DownstreamOauthManager, paths};

/// What an access token is good for: every server behind Plug, or one of
/// them. The `/mcp` route, the token's audience and the metadata address all
/// carry it as the same suffix, so they are read and written here only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resource {
    server: Option<String>,
    /// Empty for every server, else `/` and the server's path segment.
    suffix: String,
}

impl Resource {
    /// One server's resource, when its name can be part of an address.
    pub fn for_server(name: &str) -> Option<Self> {
        Some(Self {
            server: Some(name.to_owned()),
            suffix: format!("/{}", crate::config::server_segment(name)?),
        })
    }

    /// The resource `path`, `/mcp` or `/mcp/{server}`, serves.
    pub fn from_route(path: &str) -> Option<Self> {
        Self::from_suffix(path.strip_prefix(paths::MCP)?)
    }

    fn from_suffix(suffix: &str) -> Option<Self> {
        if suffix.is_empty() {
            return Some(Self::default());
        }
        Self::for_server(&crate::config::server_from_segment(
            suffix.strip_prefix('/')?,
        )?)
    }

    /// The one server this is, or `None` for all of them.
    pub fn server(&self) -> Option<&str> {
        self.server.as_deref()
    }
}

impl DownstreamOauthManager {
    /// The protected resource that covers every server.
    pub fn resource(&self) -> String {
        self.resource_url(&Resource::default())
    }

    /// The address of `resource`, which tokens for it are bound to.
    pub fn resource_url(&self, resource: &Resource) -> String {
        format!("{}{}", self.url(paths::MCP), resource.suffix)
    }

    /// The resource of this issuer at `url`.
    pub fn parse_resource(&self, url: &str) -> Option<Resource> {
        Resource::from_route(url.strip_prefix(self.base_url())?)
    }

    /// Where `resource` describes itself, as RFC 9728 has it.
    pub fn metadata_url(&self, resource: &Resource) -> String {
        match resource.server {
            Some(_) => format!(
                "{}{}",
                self.url(paths::PROTECTED_RESOURCE_METADATA_FOR_MCP),
                resource.suffix
            ),
            None => self.url(paths::PROTECTED_RESOURCE_METADATA),
        }
    }

    /// The scopes a resource advertises: `offline_access` is asked of the
    /// authorization server, not of a resource.
    pub fn resource_scopes(&self) -> Vec<String> {
        self.scopes()
            .iter()
            .filter(|scope| scope.as_str() != "offline_access")
            .cloned()
            .collect()
    }
}

/// The resource the metadata document at `path` describes.
pub(crate) fn described_at(path: &str) -> Option<Resource> {
    if path == paths::PROTECTED_RESOURCE_METADATA {
        return Some(Resource::default());
    }
    Resource::from_route(path.strip_prefix(paths::PROTECTED_RESOURCE_METADATA)?)
}
