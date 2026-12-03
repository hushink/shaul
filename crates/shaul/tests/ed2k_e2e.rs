#![cfg(feature = "ed2k")]

#[tokio::test]
async fn routes_ed2k_links_to_the_ed2k_backend() {
    let config = shaul::Config::default();
    let router = shaul::default_router(&config).unwrap();
    let link =
        shaul::Link::new("ed2k://|file|example.bin|1048576|0123456789abcdef0123456789abcdef|/")
            .unwrap();

    let routed = router
        .resolve(&link, &shaul::ParseOptions::default())
        .await
        .unwrap();

    assert_eq!(routed.backend.name(), "ed2k");
    assert_eq!(routed.parser, "ed2k");
    assert!(matches!(
        &routed.resource.kind,
        shaul::ResourceKind::Custom { protocol } if protocol == "ed2k"
    ));
    assert_eq!(
        routed
            .resource
            .metadata
            .get("ed2k.hash")
            .map(String::as_str),
        Some("0123456789abcdef0123456789abcdef")
    );
}
