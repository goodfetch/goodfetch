use super::*;
use crate::static_export::namespace::ResourceSpec;

fn sample_namespace() -> Namespace {
    let resources = vec![
        ResourceSpec {
            url: "https://example.test/blog/post.html".to_owned(),
            content_type: "text/html".to_owned(),
            is_html: true,
        },
        ResourceSpec {
            url: "https://example.test/sub/next.html".to_owned(),
            content_type: "text/html".to_owned(),
            is_html: true,
        },
        ResourceSpec {
            url: "https://example.test/sub/app.css".to_owned(),
            content_type: "text/css".to_owned(),
            is_html: false,
        },
        ResourceSpec {
            url: "https://example.test/sub/logo.png".to_owned(),
            content_type: "image/png".to_owned(),
            is_html: false,
        },
    ];
    let redirects = BTreeMap::from([(
        "https://example.test/sub/old-next".to_owned(),
        "https://example.test/sub/next.html".to_owned(),
    )]);
    Namespace::build(&resources, redirects, BTreeSet::new())
}

#[test]
fn rewrites_relative_base_redirects_fragments_and_strips_active_and_network_vectors() {
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let ns = sample_namespace();
    let mut missing = MissingCollector::default();

    let html = br##"<!doctype html>
<html>
<head>
  <base href="../sub/">
  <meta http-equiv="Refresh" content="0; url=https://evil.test/bounce">
  <link rel="preconnect" href="https://cdn.evil.test">
  <link rel="stylesheet" href="app.css">
  <link rel="stylesheet" href="https://evil.test/missing.css">
  <script src="https://evil.test/app.js"></script>
  <script>fetch("https://evil.test/beacon")</script>
  <style>
    @import "https://evil.test/remote.css";
    body { background: url(logo.png); border-image: url("https://evil.test/miss.png"); }
  </style>
</head>
<body onclick="alert(1)">
  <a href="old-next#top" ping="https://evil.test/ping" onmouseover="evil()">Next</a>
  <a href="javascript:alert(1)">Bad JS</a>
  <a href="https://evil.test/uncaptured">External</a>
  <img src="logo.png" srcset="logo.png 1x, https://evil.test/2x.png 2x" onerror="evil()">
  <img src="https://evil.test/missing.png">
  <iframe srcdoc="<script>fetch('https://evil.test/frame')</script><img src='https://evil.test/frame.png'><a href='next.html#f'>Ok</a>"></iframe>
  <form action="https://evil.test/submit"><button formaction="https://evil.test/btn">Go</button></form>
  <video poster="https://evil.test/poster.jpg" src="https://evil.test/v.mp4"></video>
  <svg><use href="#local-icon"></use><image href="https://evil.test/svg.png"></image></svg>
  <object data="https://evil.test/obj.swf"></object>
  <noscript><img src="https://evil.test/ns.gif"></noscript>
</body>
</html>"##;

    let out_bytes = sanitizer.rewrite_html(
        html,
        "https://example.test/blog/post.html",
        "index.html",
        &ns,
        &mut missing,
    );
    let out = String::from_utf8(out_bytes).unwrap();

    // `<base>` stripped after resolving relative URLs against `../sub/`.
    assert!(!out.contains("<base"));
    // Active vectors stripped.
    assert!(!out.contains("<script"));
    assert!(!out.contains("onclick"));
    assert!(!out.contains("onmouseover"));
    assert!(!out.contains("onerror"));
    assert!(!out.contains("javascript:"));
    assert!(!out.contains("<object"));
    assert!(!out.contains("<noscript"));
    assert!(!out.contains("http-equiv=\"Refresh\""));
    assert!(!out.contains("preconnect"));
    assert!(!out.contains("ping="));
    assert!(!out.contains("action=\"https://evil.test"));
    assert!(!out.contains("formaction=\"https://evil.test"));
    assert!(!out.contains("poster=\"https://evil.test"));
    // Nested srcdoc sanitized recursively!
    assert!(!out.contains("fetch('https://evil.test/frame')"));
    assert!(!out.contains("src='https://evil.test/frame.png'"));
    assert!(out.contains("pages/example.test/sub/next.html#f"));
    // Captured links, redirects + fragments, stylesheet, image, and local SVG fragment preserved!
    assert!(out.contains("href=\"pages/example.test/sub/next.html#top\""));
    assert!(out.contains("href=\"assets/example.test/sub/app.css\""));
    assert!(out.contains("url(\"assets/example.test/sub/logo.png\")"));
    assert!(out.contains("src=\"assets/example.test/sub/logo.png\""));
    assert!(out.contains("srcset=\"assets/example.test/sub/logo.png 1x\""));
    assert!(out.contains("href=\"#local-icon\""));
    // Zero live `https://evil.test` in active/resource attributes or CSS!
    assert!(!out.contains("src=\"https://evil.test"));
    assert!(!out.contains("url(\"https://evil.test"));
    assert!(!out.contains("@import \"https://evil.test"));
    // Missing items visibly marked with `data-goodfetch-missing`.
    assert!(out.contains("data-goodfetch-missing=\"https://evil.test/missing.png\""));
    assert!(out.contains("goodfetch-missing-badge"));

    let report = missing.into_vec();
    assert!(report.iter().any(|m| m.url == "https://evil.test/app.js"
        && m.kind == StaticResourceKind::ScriptStripped
        && m.reason == StaticMissingReason::ActiveCodeRemoved));
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/missing.png"
                && m.kind == StaticResourceKind::Image
                && m.reason == StaticMissingReason::NotCaptured)
    );
    assert!(report.iter().any(
        |m| m.url == "https://evil.test/remote.css" && m.kind == StaticResourceKind::Stylesheet
    ));
}
