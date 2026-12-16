use super::*;
use crate::static_export::namespace::ResourceSpec;

fn sample_namespace() -> Arc<Namespace> {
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
    Arc::new(Namespace::build(&resources, redirects, BTreeSet::new()))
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

    let out_bytes = sanitizer
        .rewrite_document(
            html,
            "https://example.test/blog/post.html",
            "index.html",
            &ns,
            DocumentKind::Html,
            &mut missing,
        )
        .unwrap();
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

#[test]
fn decodes_html_entities_in_srcdoc_meta_refresh_and_inline_style() {
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let ns = sample_namespace();
    let mut missing = MissingCollector::default();

    let html = br#"<!doctype html>
<html>
<head>
  <meta http-equiv="&#114;efresh" content="0;url=&#104;ttps://evil.test/entity-bounce">
</head>
<body>
  <div style="background: &#117;rl(https://evil.test/entity-style.png)"></div>
  <a href="&#106;avascript:alert(1)">Entity JS</a>
  <iframe srcdoc="&lt;script&gt;fetch(&#39;https://evil.test/entity-srcdoc&#39;)&lt;/script&gt;&lt;img src=&quot;https://evil.test/entity-pixel.png&quot;&gt;&lt;a href=&quot;../sub/next.html#sec&quot;&gt;Ok&lt;/a&gt;"></iframe>
</body>
</html>"#;

    let out_bytes = sanitizer
        .rewrite_document(
            html,
            "https://example.test/blog/post.html",
            "index.html",
            &ns,
            DocumentKind::Html,
            &mut missing,
        )
        .unwrap();
    let out = String::from_utf8(out_bytes).unwrap();

    assert!(!out.contains("efresh"), "entity meta refresh leaked: {out}");
    assert!(
        !out.contains("entity-style.png"),
        "entity inline style leaked: {out}"
    );
    assert!(
        !out.contains("avascript:"),
        "entity javascript href leaked: {out}"
    );
    assert!(
        !out.contains("entity-srcdoc"),
        "entity srcdoc script leaked: {out}"
    );
    assert!(
        !out.contains("src=&quot;https://evil.test/entity-pixel.png"),
        "entity srcdoc img leaked: {out}"
    );
    assert!(
        out.contains("pages/example.test/sub/next.html#sec"),
        "entity srcdoc captured link missing: {out}"
    );

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/entity-bounce"),
        "missing entity-bounce: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/entity-style.png"),
        "missing entity-style: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/entity-pixel.png"),
        "missing entity-pixel: {report:?}"
    );
}

#[test]
fn strips_css_escapes_multiline_import_and_image_set_and_src_bare_strings() {
    let ns = sample_namespace();
    let mut missing = MissingCollector::default();

    let css = concat!(
        "\n",
        "@\\69mport \"https://evil.test/esc-a.css\";\n",
        "@\\69 ",
        "m",
        "port \\75rl(\"https://evil.test/esc-b.css\");\n",
        "@import\n",
        "  \"https://evil.test/multiline.css\";\n",
        "@import /* comment */ \"https://evil.test/comment-import.css\" screen and (min-width: 1px);\n",
        ".a { background: \\75rl(\"https://evil.test/esc-u1.png\"); }\n",
        ".b { background: u\\72l(https://evil.test/esc-u2.png); }\n",
        ".c { background: \\75\\72\\6c(\"\\68ttps://evil.test/esc-u3.png\"); }\n",
        ".d { background-image: image-set(\"https://evil.test/iset-1.png\" 1x, \"logo.png\" 2x type(\"image/png\")); }\n",
        ".e { background-image: -webkit-image-set(\"https://evil.test/iset-wk.png\" 1x, url(\"https://evil.test/iset-url.png\") 2x); }\n",
        ".f { background-image: im\\61ge-set(\"https://evil.test/iset-esc.png\" 1x); }\n",
        ".g { background-image: src(\"https://evil.test/css-src.png\"); }\n",
        ".h { background-image: src(\"logo.png\"); }\n",
    );

    let out = rewrite_css_text(
        css,
        "https://example.test/sub/app.css",
        "assets/example.test/sub/app.css",
        &ns,
        &mut missing,
    );

    assert!(
        !out.contains("evil.test"),
        "CSS bypass leaked evil.test: {out}"
    );
    assert!(
        out.contains(r#"type("image/png")"#),
        "image-set type() must be preserved: {out}"
    );
    assert!(
        out.contains("logo.png"),
        "captured logo.png inside image-set/src must be rewritten: {out}"
    );

    let report = missing.into_vec();
    for expected in [
        "https://evil.test/esc-a.css",
        "https://evil.test/esc-b.css",
        "https://evil.test/multiline.css",
        "https://evil.test/comment-import.css",
        "https://evil.test/esc-u1.png",
        "https://evil.test/esc-u2.png",
        "https://evil.test/esc-u3.png",
        "https://evil.test/iset-1.png",
        "https://evil.test/iset-wk.png",
        "https://evil.test/iset-url.png",
        "https://evil.test/iset-esc.png",
        "https://evil.test/css-src.png",
    ] {
        assert!(
            report.iter().any(|m| m.url == expected),
            "expected {expected} in missing report: {report:?}"
        );
    }
}

#[test]
fn strips_input_src_multi_rel_imagesrcset_and_svg_xml_pi_smil_presentation_xlink() {
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let ns = sample_namespace();
    let mut missing = MissingCollector::default();

    let html = br#"<!doctype html>
<html>
<head>
  <link rel="stylesheet preload" as="image" href="../sub/app.css" imagesrcset="https://evil.test/link-img.png 1x">
</head>
<body>
  <input type="image" src="https://evil.test/input-btn.png" formaction="https://evil.test/act">
  <input type="image" src="../sub/logo.png">
  <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">
    <style>rect { fill: &#117;rl(https://evil.test/svg-style-ent.svg#g); }</style>
    <rect fill="url(https://evil.test/fill.svg#grad)" stroke="url(#local-stroke)" filter="url(https://evil.test/filt.svg#f)" mask="url(https://evil.test/mask.svg#m)" clip-path="url(https://evil.test/clip.svg#c)" marker-start="url(https://evil.test/ms.svg#s)" marker-mid="url(https://evil.test/mm.svg#m)" marker-end="url(https://evil.test/me.svg#e)" cursor="url(https://evil.test/cur.cur), auto"/>
    <image><set attributeName="href" to="https://evil.test/smil.png"/></image>
    <animate attributeName="href" from="https://evil.test/smil2.png" to="https://evil.test/smil3.png"/>
    <a xlink:href="javascript:alert(1)">Bad SVG link</a>
    <a xlink:href="https://evil.test/svg-ext">Ext SVG link</a>
    <a xlink:href="../sub/next.html#svg">Captured SVG link</a>
  </svg>
</body>
</html>"#;

    let out_bytes = sanitizer
        .rewrite_document(
            html,
            "https://example.test/blog/post.html",
            "index.html",
            &ns,
            DocumentKind::Html,
            &mut missing,
        )
        .unwrap();
    let out = String::from_utf8(out_bytes).unwrap();

    assert!(
        !out.contains("preload"),
        "multi-token link rel kept preload: {out}"
    );
    assert!(
        !out.contains("imagesrcset"),
        "link imagesrcset survived: {out}"
    );
    assert!(
        out.contains(r#"rel="stylesheet""#)
            && out.contains(r#"href="assets/example.test/sub/app.css""#),
        "stylesheet link should stay rewritten: {out}"
    );
    assert!(
        !out.contains("src=\"https://evil.test/input-btn.png\""),
        "input type=image src survived: {out}"
    );
    assert!(
        out.contains(r#"src="assets/example.test/sub/logo.png""#),
        "captured input src should be rewritten: {out}"
    );
    assert!(
        !out.contains("svg-style-ent.svg"),
        "SVG entity-encoded <style> leaked: {out}"
    );
    assert!(!out.contains("fill.svg"), "SVG fill url() leaked: {out}");
    assert!(
        out.contains("url(#local-stroke)"),
        "local SVG #fragment should be preserved: {out}"
    );
    assert!(!out.contains("filt.svg"), "SVG filter url() leaked: {out}");
    assert!(!out.contains("mask.svg"), "SVG mask url() leaked: {out}");
    assert!(
        !out.contains("clip.svg"),
        "SVG clip-path url() leaked: {out}"
    );
    assert!(!out.contains("ms.svg"), "SVG marker-start leaked: {out}");
    assert!(!out.contains("mm.svg"), "SVG marker-mid leaked: {out}");
    assert!(!out.contains("me.svg"), "SVG marker-end leaked: {out}");
    assert!(!out.contains("cur.cur"), "SVG cursor leaked: {out}");
    assert!(!out.contains("<set"), "SMIL <set> survived: {out}");
    assert!(!out.contains("<animate"), "SMIL <animate> survived: {out}");
    assert!(
        !out.contains("javascript:alert"),
        "SVG xlink:href javascript survived: {out}"
    );
    assert!(
        !out.contains(r#"xlink:href="https://evil.test/svg-ext""#),
        "SVG external xlink:href survived: {out}"
    );
    assert!(
        out.contains(r#"xlink:href="pages/example.test/sub/next.html#svg""#),
        "SVG captured xlink:href should be rewritten: {out}"
    );

    // Standalone SVG XML processing instruction `<?xml-stylesheet ...?>` and CDATA `<style>`.
    let svg = br#"<?xml version="1.0" encoding="UTF-8"?>
<?xml-stylesheet type="text/css" href="https://evil.test/pi.css"?>
<svg xmlns="http://www.w3.org/2000/svg"><style><![CDATA[@\69mport "https://evil.test/svg-cdata.css";]]></style><rect width="10" height="10"/></svg>"#;
    let svg_out = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg,
                "https://example.test/sub/icon.svg",
                "assets/example.test/sub/icon.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        svg_out.contains("<?xml version=\"1.0\""),
        "XML declaration should be preserved: {svg_out}"
    );
    assert!(
        !svg_out.contains("xml-stylesheet"),
        "xml-stylesheet PI survived: {svg_out}"
    );
    assert!(
        !svg_out.contains("evil.test/pi.css"),
        "xml-stylesheet PI href survived: {svg_out}"
    );
    assert!(
        !svg_out.contains("svg-cdata.css"),
        "SVG CDATA style @import survived: {svg_out}"
    );

    let report = missing.into_vec();
    for expected in [
        "https://evil.test/link-img.png",
        "https://evil.test/input-btn.png",
        "https://evil.test/svg-style-ent.svg",
        "https://evil.test/fill.svg",
        "https://evil.test/smil.png",
        "https://evil.test/pi.css",
        "https://evil.test/svg-cdata.css",
    ] {
        assert!(
            report.iter().any(|m| m.url == expected),
            "expected {expected} in missing report: {report:?}"
        );
    }
}
