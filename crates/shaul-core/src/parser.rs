use std::sync::Arc;

use async_trait::async_trait;

use crate::checksum::Checksum;
use crate::error::{Error, Result};
use crate::header::RequestOptions;
use crate::link::Link;
use crate::resource::Resource;

/// Inputs a parser may use while turning a [`Link`] into a [`Resource`].
#[derive(Clone, Debug, Default)]
pub struct ParseOptions {
    /// Request headers and authentication to use for metadata requests and to
    /// carry into the produced files.
    pub request: RequestOptions,
    /// User-supplied checksum, applied to a single-file resource.
    pub checksum: Option<Checksum>,
    /// Provider revision (branch, tag or commit) requested by the user.
    pub revision: Option<String>,
    /// Glob patterns selecting files from a multi-file resource.
    pub include: Vec<String>,
    /// Glob patterns excluding files from a multi-file resource.
    pub exclude: Vec<String>,
    /// DASH Period id or 1-based index.
    pub period: Option<String>,
    /// Allow incompatible static DASH Periods to be remuxed.
    pub remux_periods: bool,
    /// Alternate HTTP(S) sources for a manifest or playlist.
    pub mirrors: Vec<url::Url>,
    /// Glob patterns selecting an HLS/DASH audio rendition.
    pub audio_include: Vec<String>,
    /// Glob patterns excluding HLS/DASH audio renditions.
    pub audio_exclude: Vec<String>,
}

/// Turns a raw `Link` into a `Resource`. Parsers may perform network I/O to
/// discover file lists (Hub) but must not transfer file contents.
#[async_trait]
pub trait LinkParser: Send + Sync {
    /// Short, stable identifier such as `http` or `huggingface`, used in
    /// diagnostics and reported by [`Router`](crate::router::Router).
    fn name(&self) -> &'static str;
    /// Returns `true` when this parser claims `link`. The check must be cheap
    /// and free of side effects, because registration order decides which
    /// parser is asked first.
    fn supports(&self, link: &Link) -> bool;
    /// Builds the protocol-agnostic resource for a claimed link.
    async fn parse(&self, link: &Link, options: &ParseOptions) -> Result<Resource>;
}

/// Ordered collection of [`LinkParser`]s. Lookups always follow registration
/// order.
#[derive(Clone, Default)]
pub struct ParserRegistry {
    parsers: Vec<Arc<dyn LinkParser>>,
}

impl ParserRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a parser; later registrations are consulted after earlier ones.
    pub fn register(&mut self, parser: Arc<dyn LinkParser>) {
        self.parsers.push(parser);
    }

    /// Builder-style variant of [`ParserRegistry::register`].
    pub fn with(mut self, parser: Arc<dyn LinkParser>) -> Self {
        self.register(parser);
        self
    }

    /// Iterates over registered parsers in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn LinkParser>> {
        self.parsers.iter()
    }

    /// Returns `true` when no parser has been registered.
    pub fn is_empty(&self) -> bool {
        self.parsers.is_empty()
    }

    /// Parses `link` with the first parser that claims it. A claimed link is
    /// authoritative: a parse error is returned instead of asking later
    /// parsers, so a Hub metadata failure cannot silently fall through to a
    /// generic HTTP download.
    pub async fn parse(&self, link: &Link, options: &ParseOptions) -> Result<Resource> {
        self.parse_claimed(link, options)
            .await?
            .map(|(_, resource)| resource)
            .ok_or_else(|| Error::NoParser(link.to_string()))
    }

    /// Returns the first claiming parser's name and resource, or `None` when
    /// no parser claimed the link.
    pub(crate) async fn parse_claimed(
        &self,
        link: &Link,
        options: &ParseOptions,
    ) -> Result<Option<(&'static str, Resource)>> {
        for parser in &self.parsers {
            if parser.supports(link) {
                let resource = parser.parse(link, options).await?;
                return Ok(Some((parser.name(), resource)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingParser;

    #[async_trait]
    impl LinkParser for FailingParser {
        fn name(&self) -> &'static str {
            "failing"
        }

        fn supports(&self, _link: &Link) -> bool {
            true
        }

        async fn parse(&self, _link: &Link, _options: &ParseOptions) -> Result<Resource> {
            Err(Error::Backend("first claimed".to_string()))
        }
    }

    struct SuccessParser;

    #[async_trait]
    impl LinkParser for SuccessParser {
        fn name(&self) -> &'static str {
            "success"
        }

        fn supports(&self, _link: &Link) -> bool {
            true
        }

        async fn parse(&self, link: &Link, options: &ParseOptions) -> Result<Resource> {
            Resource::http_file(
                url::Url::parse(link.as_str()).unwrap(),
                options.request.clone(),
                None,
            )
        }
    }

    #[tokio::test]
    async fn first_claiming_parser_is_authoritative() {
        let registry = ParserRegistry::new()
            .with(Arc::new(FailingParser))
            .with(Arc::new(SuccessParser));
        let link = Link::new("https://example.com/file").unwrap();
        let error = registry
            .parse(&link, &ParseOptions::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("first claimed"),
            "unexpected error: {error}"
        );
    }
}
