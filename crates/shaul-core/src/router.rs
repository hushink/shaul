use std::sync::Arc;

use crate::backend::DownloadBackend;
use crate::error::{Error, Result};
use crate::link::Link;
use crate::parser::{LinkParser, ParseOptions, ParserRegistry};
use crate::resource::{Resource, ResourceKind};

/// A parsed resource together with the parser and backend selected for it.
#[derive(Clone)]
pub struct RoutedResource {
    /// The protocol-agnostic resource produced by the parser.
    pub resource: Resource,
    /// The first registered backend whose `supports` accepted the resource.
    pub backend: Arc<dyn DownloadBackend>,
    /// Name of the parser that produced the resource.
    pub parser: &'static str,
}

/// Resolves links through an ordered parser list and selects the first
/// backend that supports the resulting resource.
pub struct Router {
    parsers: ParserRegistry,
    backends: Vec<Arc<dyn DownloadBackend>>,
}

impl Router {
    /// Creates a router from parser and backend lists. Both lists are ordered:
    /// the first parser that claims a link and the first backend that supports
    /// the resulting resource win.
    pub fn new(parsers: ParserRegistry, backends: Vec<Arc<dyn DownloadBackend>>) -> Self {
        Self { parsers, backends }
    }

    /// Returns the parser registry used by [`Router::resolve`].
    pub fn parsers(&self) -> &ParserRegistry {
        &self.parsers
    }

    /// Returns the backends in priority order.
    pub fn backends(&self) -> &[Arc<dyn DownloadBackend>] {
        &self.backends
    }

    /// The first parser that claims a link is authoritative. Falling through
    /// to a later parser after a Hub metadata error would silently download
    /// an HTML page as if it were a file, so parse errors are propagated.
    pub async fn resolve(&self, link: &Link, options: &ParseOptions) -> Result<RoutedResource> {
        let Some((parser, resource)) = self.parsers.parse_claimed(link, options).await? else {
            return Err(Error::NoParser(link.to_string()));
        };
        let backend = self.backend_for(&resource)?;
        if (options.request.method.is_some() || options.request.body.is_some())
            && !matches!(resource.kind, ResourceKind::Http)
        {
            return Err(Error::Config(format!(
                "HTTP method/body require a direct HTTP(S) link (selected backend: {})",
                backend.name()
            )));
        }
        Ok(RoutedResource {
            resource,
            backend,
            parser,
        })
    }

    /// Returns the first registered backend that supports `resource`, or
    /// [`Error::NoBackend`] when none does.
    pub fn backend_for(&self, resource: &Resource) -> Result<Arc<dyn DownloadBackend>> {
        self.backends
            .iter()
            .find(|backend| backend.supports(resource))
            .cloned()
            .ok_or_else(|| Error::NoBackend(format!("{:?}", resource.kind)))
    }
}

/// Erases a concrete parser into the trait object accepted by
/// [`ParserRegistry::register`](crate::parser::ParserRegistry::register).
pub fn parser_arc(parser: impl LinkParser + 'static) -> Arc<dyn LinkParser> {
    Arc::new(parser)
}

/// Erases a concrete backend into the trait object accepted by
/// [`Router::new`].
pub fn backend_arc(backend: impl DownloadBackend + 'static) -> Arc<dyn DownloadBackend> {
    Arc::new(backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendCapabilities, DownloadBackend, DownloadOutcome, DownloadRequest};
    use crate::header::RequestOptions;
    use crate::resource::{Resource, ResourceKind};
    use async_trait::async_trait;

    struct AnyBackend;

    #[async_trait]
    impl DownloadBackend for AnyBackend {
        fn name(&self) -> &'static str {
            "custom"
        }

        fn capabilities(&self) -> BackendCapabilities {
            BackendCapabilities::default()
        }

        fn supports(&self, _resource: &Resource) -> bool {
            true
        }

        async fn download(&self, _request: DownloadRequest) -> Result<DownloadOutcome> {
            unreachable!("router tests never download")
        }
    }

    struct KindParser {
        kind: ResourceKind,
    }

    #[async_trait]
    impl LinkParser for KindParser {
        fn name(&self) -> &'static str {
            "kind"
        }

        fn supports(&self, _link: &Link) -> bool {
            true
        }

        async fn parse(&self, link: &Link, options: &ParseOptions) -> Result<Resource> {
            let mut resource = Resource::http_file(
                url::Url::parse(link.as_str()).unwrap(),
                options.request.clone(),
                None,
            )?;
            resource.kind = self.kind.clone();
            Ok(resource)
        }
    }

    fn router(kind: ResourceKind) -> Router {
        Router::new(
            ParserRegistry::new().with(Arc::new(KindParser { kind })),
            vec![Arc::new(AnyBackend)],
        )
    }

    #[tokio::test]
    async fn method_body_follows_resource_kind_not_backend_name() {
        let router = router(ResourceKind::Http);
        let options = ParseOptions {
            request: RequestOptions {
                method: Some("POST".to_string()),
                ..RequestOptions::default()
            },
            ..ParseOptions::default()
        };
        router
            .resolve(&Link::new("https://example.com/file").unwrap(), &options)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn method_body_is_rejected_for_non_http_resources() {
        let router = router(ResourceKind::Custom {
            protocol: "demo".to_string(),
        });
        let options = ParseOptions {
            request: RequestOptions {
                method: Some("POST".to_string()),
                ..RequestOptions::default()
            },
            ..ParseOptions::default()
        };
        let error = match router
            .resolve(&Link::new("https://example.com/file").unwrap(), &options)
            .await
        {
            Ok(_) => panic!("expected method/body rejection"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("require a direct HTTP"),
            "unexpected error: {error}"
        );
    }
}
