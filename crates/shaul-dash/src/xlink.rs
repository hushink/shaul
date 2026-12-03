//! XLink resolution for DASH manifests.

use std::future::Future;
use std::pin::Pin;

use shaul_core::{Error, RequestOptions, Result};
use shaul_http::segment::request_for_origin;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::client::DashClient;
use crate::mpd::{DashManifest, Node, parse_xml};

const MAX_XLINK_DEPTH: usize = 8;
const MAX_XLINK_DOCUMENTS: usize = 64;
const MAX_XLINK_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct XlinkBudget {
    documents: usize,
    bytes: usize,
}

impl XlinkBudget {
    fn record(&mut self, bytes: usize) -> Result<()> {
        self.documents += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.documents > MAX_XLINK_DOCUMENTS {
            return Err(Error::Backend(format!(
                "DASH xlink resolution requested too many documents (limit {MAX_XLINK_DOCUMENTS})"
            )));
        }
        if self.bytes > MAX_XLINK_BYTES {
            return Err(Error::Backend(format!(
                "DASH xlink documents are too large (limit {MAX_XLINK_BYTES} bytes)"
            )));
        }
        Ok(())
    }
}

/// Fetches and resolves `xlink:href` references, then builds the manifest.
pub(crate) async fn parse_manifest(
    url: &Url,
    text: &str,
    client: &DashClient,
    request: &RequestOptions,
    trust_origin: &Url,
    cancel: &CancellationToken,
) -> Result<DashManifest> {
    let root = parse_xml(text)?;
    if root.attributes.contains_key("href") {
        return Err(Error::Backend(
            "DASH MPD@xlink:href is not supported".to_string(),
        ));
    }
    let mut budget = XlinkBudget::default();
    let root = resolve_node(
        root,
        url.clone(),
        trust_origin.clone(),
        client,
        request,
        cancel,
        &mut budget,
        0,
    )
    .await?;
    DashManifest::from_node(url, &root)
}

#[allow(clippy::too_many_arguments)]
fn resolve_node<'a>(
    node: Node,
    document_url: Url,
    trust_origin: Url,
    client: &'a DashClient,
    request: &'a RequestOptions,
    cancel: &'a CancellationToken,
    budget: &'a mut XlinkBudget,
    depth: usize,
) -> Pin<Box<dyn Future<Output = Result<Node>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_XLINK_DEPTH {
            return Err(Error::Backend(
                "DASH xlink:href nesting is too deep".to_string(),
            ));
        }
        if let Some(href) = node.attributes.get("href").cloned() {
            if node
                .attributes
                .get("actuate")
                .is_some_and(|value| value.eq_ignore_ascii_case("onRequest"))
            {
                return Err(Error::Backend(
                    "DASH xlink:href with actuate=\"onRequest\" is not supported".to_string(),
                ));
            }
            if !node.children.is_empty() || !node.text.trim().is_empty() {
                return Err(Error::Backend(
                    "DASH xlink:href elements must not contain local content".to_string(),
                ));
            }
            let target = document_url.join(&href).map_err(|error| {
                Error::Backend(format!("invalid DASH xlink:href {href}: {error}"))
            })?;
            if !matches!(target.scheme(), "http" | "https") {
                return Err(Error::Backend(format!(
                    "DASH xlink:href must use http or https: {target}"
                )));
            }
            let options = request_for_origin(request, &trust_origin, &target);
            let (text, final_url) = client.fetch_text(&target, &options, cancel).await?;
            budget.record(text.len())?;
            let remote = parse_xml(&text)?;
            let element = select_element(remote, &node.name)?;
            let mut element = resolve_node(
                element,
                final_url,
                trust_origin,
                client,
                request,
                cancel,
                budget,
                depth + 1,
            )
            .await?;
            for (key, value) in node.attributes {
                if !is_xlink_attribute(&key) {
                    element.attributes.entry(key).or_insert(value);
                }
            }
            element.attributes.remove("href");
            return Ok(element);
        }

        let mut node = node;
        let children = std::mem::take(&mut node.children);
        let mut resolved = Vec::with_capacity(children.len());
        for child in children {
            resolved.push(
                resolve_node(
                    child,
                    document_url.clone(),
                    trust_origin.clone(),
                    client,
                    request,
                    cancel,
                    &mut *budget,
                    depth,
                )
                .await?,
            );
        }
        node.children = resolved;
        Ok(node)
    })
}

fn select_element(root: Node, name: &str) -> Result<Node> {
    if root.name == name {
        return Ok(root);
    }
    if root.name == "MPD" {
        let mut matching = root.children.into_iter().filter(|child| child.name == name);
        if let Some(child) = matching.next() {
            if matching.next().is_some() {
                return Err(Error::Backend(format!(
                    "DASH xlink document contains multiple {name} elements"
                )));
            }
            return Ok(child);
        }
    }
    Err(Error::Backend(format!(
        "DASH xlink document root {} does not contain a {name}",
        root.name
    )))
}

fn is_xlink_attribute(name: &str) -> bool {
    matches!(
        name,
        "href" | "actuate" | "show" | "role" | "arcrole" | "title" | "type"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use shaul_core::CoreConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_xlink_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/");
                    let body: &[u8] = match path {
                        "/main/period.xml" => {
                            br#"<Period id="p1">
                          <AdaptationSet mimeType="video/mp4" href="nested.xml"/>
                        </Period>"#
                        }
                        "/main/nested.xml" => {
                            br#"<AdaptationSet mimeType="video/mp4">
                          <Representation id="v" bandwidth="1">
                            <SegmentTemplate media="seg-$Number$.m4s" initialization="init.mp4"
                                timescale="1000" startNumber="1">
                              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
                            </SegmentTemplate>
                          </Representation>
                        </AdaptationSet>"#
                        }
                        "/wrapped.xml" => {
                            br#"<MPD><Period id="pw">
                          <AdaptationSet mimeType="video/mp4">
                            <Representation id="v" bandwidth="1">
                              <SegmentTemplate media="wseg-$Number$.m4s" timescale="1000"
                                  startNumber="1">
                                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
                              </SegmentTemplate>
                            </Representation>
                          </AdaptationSet>
                        </Period></MPD>"#
                        }
                        "/cycle/period.xml" => br#"<Period id="loop" href="period.xml"/>"#,
                        _ => b"not found",
                    };
                    let status = if body == b"not found" {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (origin, handle)
    }

    fn client() -> Arc<DashClient> {
        Arc::new(DashClient::new(&CoreConfig::default()).unwrap())
    }

    #[tokio::test]
    async fn resolves_nested_relative_xlink_references() {
        let (origin, server) = spawn_xlink_server().await;
        let main_url = Url::parse(&format!("{origin}/main/main.mpd")).unwrap();
        let cancel = CancellationToken::new();
        let manifest = parse_manifest(
            &main_url,
            r#"<MPD type="static"><Period href="period.xml" actuate="onLoad"/></MPD>"#,
            &client(),
            &RequestOptions::default(),
            &main_url,
            &cancel,
        )
        .await
        .unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(
            selected.segments[0].url.as_str(),
            format!("{origin}/main/seg-1.m4s")
        );
        assert_eq!(
            selected.initialization.as_ref().unwrap().url.as_str(),
            format!("{origin}/main/init.mp4")
        );
        server.abort();
    }

    #[tokio::test]
    async fn accepts_an_mpd_wrapper_for_a_period_reference() {
        let (origin, server) = spawn_xlink_server().await;
        let main_url = Url::parse(&format!("{origin}/main.mpd")).unwrap();
        let cancel = CancellationToken::new();
        let manifest = parse_manifest(
            &main_url,
            r#"<MPD type="static"><Period href="wrapped.xml"/></MPD>"#,
            &client(),
            &RequestOptions::default(),
            &main_url,
            &cancel,
        )
        .await
        .unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(
            selected.segments[0].url.as_str(),
            format!("{origin}/wseg-1.m4s")
        );
        server.abort();
    }

    #[tokio::test]
    async fn rejects_on_request_xlinks() {
        let main_url = Url::parse("https://example.com/main.mpd").unwrap();
        let cancel = CancellationToken::new();
        let error = parse_manifest(
            &main_url,
            r#"<MPD type="static"><Period href="period.xml" actuate="onRequest"/></MPD>"#,
            &client(),
            &RequestOptions::default(),
            &main_url,
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("onRequest"), "{error}");
    }

    #[tokio::test]
    async fn rejects_recursive_xlinks() {
        let (origin, server) = spawn_xlink_server().await;
        let main_url = Url::parse(&format!("{origin}/main.mpd")).unwrap();
        let cancel = CancellationToken::new();
        let error = parse_manifest(
            &main_url,
            r#"<MPD type="static"><Period href="cycle/period.xml"/></MPD>"#,
            &client(),
            &RequestOptions::default(),
            &main_url,
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("too deep"), "{error}");
        server.abort();
    }

    #[test]
    fn xlink_budget_limits_document_count_and_total_bytes() {
        let mut budget = XlinkBudget::default();
        for _ in 0..MAX_XLINK_DOCUMENTS {
            budget.record(0).unwrap();
        }
        let error = budget.record(0).unwrap_err();
        assert!(error.to_string().contains("too many"), "{error}");

        let mut budget = XlinkBudget::default();
        let error = budget.record(MAX_XLINK_BYTES + 1).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
    }

    #[tokio::test]
    async fn rejects_local_content_on_an_xlink_element() {
        let main_url = Url::parse("https://example.com/main.mpd").unwrap();
        let cancel = CancellationToken::new();
        let error = parse_manifest(
            &main_url,
            r#"<MPD type="static"><Period href="period.xml"><AdaptationSet/></Period></MPD>"#,
            &client(),
            &RequestOptions::default(),
            &main_url,
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("local content"), "{error}");
    }
}
