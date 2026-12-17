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

#[test]
fn css_image_functions_fail_closed_on_var_env_attr_and_reject_data_imports() {
    let ns = sample_namespace();
    let mut missing = MissingCollector::default();
    let css = r#"
        :root { --x: "https://evil.test/var.png"; }
        @import "data:image/png,@import url(https://evil.test/di.css)";
        @import "data:,";
        .a { background-image: image-set(var(--x) 1x, linear-gradient(red, blue) 2x); }
        .b { background-image: -webkit-image-set(var(--x) 1x); }
        .c { background-image: image(var(--x)); }
        .d { background-image: cross-fade(var(--x) 50%, red); }
        .e { background-image: -webkit-cross-fade(var(--x), url("https://evil.test/cf.png"), 50%); }
        .f { background-image: image-set(attr(data-u) 1x, env(--e) 2x, cross-fade(var(--x) 50%, red) 3x); }
    "#;
    let out = rewrite_css_text(
        css,
        "https://example.test/sub/app.css",
        "assets/example.test/sub/app.css",
        &ns,
        &mut missing,
    );
    assert!(!out.contains("var(--x)"), "var() survived: {out}");
    assert!(!out.contains("attr(data-u)"), "attr() survived: {out}");
    assert!(!out.contains("env(--e)"), "env() survived: {out}");
    assert!(!out.contains("@import"), "data: @import survived: {out}");
    assert!(
        !out.contains("evil.test/di.css") && !out.contains("evil.test/cf.png"),
        "external URL leaked: {out}"
    );
    assert!(
        out.contains("linear-gradient(red, blue)"),
        "pure gradient inside image-set should be preserved: {out}"
    );
    assert!(
        out.contains(r#"image-set("data:," 1x, linear-gradient(red, blue) 2x)"#),
        "expected fail-closed image-set: {out}"
    );
    assert!(
        out.contains(r#"-webkit-image-set("data:," 1x)"#),
        "expected fail-closed -webkit-image-set: {out}"
    );
    assert!(
        out.contains(r#"image(url("data:,"))"#),
        "expected fail-closed image(): {out}"
    );
    assert!(
        out.contains(r#"cross-fade(url("data:,") 50%, red)"#),
        "expected fail-closed cross-fade(): {out}"
    );
    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "var(--x)"
                && m.reason == StaticMissingReason::ExternalReferenceStripped),
        "expected stripped var(--x) in report: {report:?}"
    );
}

#[test]
fn prefixed_svg_xml_tags_attrs_doctype_and_split_style_chunks_strip_leaks() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let svg = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE svg SYSTEM "https://evil.test/ext.dtd" [
  <!ENTITY leak SYSTEM "https://evil.test/ent">
]>
<svg:svg xmlns:svg="http://www.w3.org/2000/svg" xmlns:x="http://www.w3.org/1999/xlink" xmlns:xhtml="http://www.w3.org/1999/xhtml">
  <xhtml:head><title>NotHtmlHead</title></xhtml:head>
  <svg:script x:href="https://evil.test/ns-script.js">alert(1)</svg:script>
  <svg:style>rect { fill: url(https://evil.test/ns-plain.svg#g); }</svg:style>
  <svg:style><![CDATA[rect { background: url(https://evil.test/ns-cdata.png); }]]></svg:style>
  <svg:image x:href="https://evil.test/ns-img.png" width="10" height="10"/>
  <svg:set attributeName="href" to="https://evil.test/ns-set.png"/>
  <xhtml:iframe src="https://evil.test/ns-frame.html"/>
  <svg:a x:href="https://example.test/sub/next.html#ns">Next</svg:a>
</svg:svg>"#;
    let svg_out = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg,
                "https://example.test/sub/ns.svg",
                "assets/example.test/sub/ns.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(svg_out.contains("<?xml version=\"1.0\""), "{svg_out}");
    assert!(
        !svg_out.contains("<!DOCTYPE"),
        "DOCTYPE survived: {svg_out}"
    );
    assert!(!svg_out.contains("<!ENTITY"), "ENTITY survived: {svg_out}");
    assert!(
        !svg_out.contains("svg:script"),
        "svg:script survived: {svg_out}"
    );
    assert!(!svg_out.contains("svg:set"), "svg:set survived: {svg_out}");
    assert!(
        !svg_out.contains("rel=\"icon\""),
        "HTML favicon leaked into SVG: {svg_out}"
    );
    assert!(!svg_out.contains("evil.test/ns-plain.svg"), "{svg_out}");
    assert!(!svg_out.contains("evil.test/ns-cdata.png"), "{svg_out}");
    assert!(
        !svg_out.contains("x:href=\"https://evil.test/ns-img.png\""),
        "{svg_out}"
    );
    assert!(
        !svg_out.contains("src=\"https://evil.test/ns-frame.html\""),
        "{svg_out}"
    );
    assert!(
        svg_out.contains(r#"x:href="../../../pages/example.test/sub/next.html#ns""#),
        "captured x:href should be rewritten: {svg_out}"
    );

    // Inline `<svg><style>` comment-split and CDATA-split CSS tokens + HTML `<style>` combinator.
    let html = br"<html><head><style>div > p { color: red; } .x { background: url(https://evil.test/h.png); }</style></head>
<body><svg><style>a { background: u<!--x-->rl(https://evil.test/comment-split.png); }</style>
<style>b { background: u<![CDATA[rl(https://evil.test/cdata-split.png)]]>; }</style></svg></body></html>";
    let html_out = String::from_utf8(
        sanitizer
            .rewrite_document(
                html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        html_out.contains("div > p { color: red; }"),
        "HTML <style> child combinator should not be entity-escaped: {html_out}"
    );
    assert!(
        !html_out.contains("comment-split.png"),
        "comment-split url() leaked: {html_out}"
    );
    assert!(
        !html_out.contains("cdata-split.png"),
        "CDATA-split url() leaked: {html_out}"
    );
    assert!(!html_out.contains("evil.test/h.png"), "{html_out}");
}

#[test]
fn data_uri_allowlist_and_stylesheet_frame_rejection() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let html = br#"<html><head>
        <link rel="stylesheet" href="data:image/png,@import url(https://evil.test/quirks.css)">
        <link rel="stylesheet" href="data:,">
        <link rel="icon" href="data:,">
    </head><body>
        <img id="good-png" src="data:image/png;base64,iVBORw0KGgo=">
        <img id="bad-empty" src="data:,@import url(https://evil.test/e.css)">
        <img id="bad-b64" src="data:;base64,SGVsbG8=">
        <img id="bad-nocomma" src="data:image/png">
        <audio id="bad-m3u" src="data:audio/x-mpegurl,https://evil.test/p.m3u8"></audio>
        <audio id="good-mp3" src="data:audio/mpeg;base64,AAAA"></audio>
        <iframe id="bad-frame" src="data:image/png;base64,iVBORw0KGgo="></iframe>
    </body></html>"#;

    let out = String::from_utf8(
        sanitizer
            .rewrite_document(
                html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();

    assert!(
        !out.contains("quirks.css"),
        "quirks data: stylesheet survived: {out}"
    );
    assert!(
        !out.contains(r#"rel="stylesheet""#),
        "data: stylesheet link survived: {out}"
    );
    assert!(
        out.contains(r#"<link rel="icon" href="data:,">"#),
        "inert icon missing: {out}"
    );
    assert!(
        out.contains(r#"id="good-png" src="data:image/png;base64,iVBORw0KGgo=""#),
        "safe raster data: PNG should remain: {out}"
    );
    assert!(
        out.contains(r#"id="good-mp3" src="data:audio/mpeg;base64,AAAA""#),
        "safe audio/mpeg data: URI should remain: {out}"
    );
    assert!(
        !out.contains("data:,@import"),
        "non-empty empty-meta data: survived: {out}"
    );
    assert!(
        !out.contains("data:;base64"),
        "empty media-type base64 data: survived: {out}"
    );
    assert!(
        !out.contains("audio/x-mpegurl"),
        "playlist data: survived: {out}"
    );
    assert!(
        !out.contains(r#"id="bad-frame" src="data:"#),
        "iframe data: src survived: {out}"
    );
}

#[test]
fn html_decorative_self_closing_style_script_noscript_and_integration_points_are_sanitized() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let html = br#"<!doctype html><html><body>
        <style/>body { background: url("https://evil.test/sc-style.png"); } @import url("https://evil.test/sc-a.css");</style>
        <script/>var x = "<img src='https://evil.test/sc-script.png' onerror='fetch(`https://evil.test/xss`)'>";</script>
        <noscript/><img src="https://evil.test/sc-noscript.png"></noscript>
        <object/><img src="https://evil.test/sc-object.png"></object>
        <svg><foreignObject><style/>p { background: url("https://evil.test/foreign-style.png"); }</style><script/>var y = "<img src='https://evil.test/foreign-script.png' onerror='alert(1)'>";</script></foreignObject></svg>
        <p id="tail-keep">KeepMe</p>
    </body></html>"#;

    let out = String::from_utf8(
        sanitizer
            .rewrite_document(
                html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();

    assert!(
        !out.contains("evil.test/sc-style.png"),
        "<style/> CSS URL leaked: {out}"
    );
    assert!(
        !out.contains("evil.test/sc-a.css"),
        "<style/> @import leaked: {out}"
    );
    assert!(
        !out.contains("evil.test/sc-script.png") && !out.contains("evil.test/xss"),
        "<script/> body leaked into DOM: {out}"
    );
    assert!(
        !out.contains("evil.test/sc-noscript.png"),
        "<noscript/> body leaked into DOM: {out}"
    );
    assert!(
        !out.contains("evil.test/sc-object.png"),
        "<object/> body leaked into DOM: {out}"
    );
    assert!(
        !out.contains("evil.test/foreign-style.png"),
        "<svg><foreignObject><style/> leaked: {out}"
    );
    assert!(
        !out.contains("evil.test/foreign-script.png"),
        "<svg><foreignObject><script/> leaked: {out}"
    );
    assert!(
        out.contains(r#"<p id="tail-keep">KeepMe</p>"#),
        "trailing content should survive: {out}"
    );

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/sc-style.png"),
        "expected sc-style.png in missing report: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/foreign-style.png"),
        "expected foreign-style.png in missing report: {report:?}"
    );
}

#[test]
fn mathml_style_escapes_text_against_mxss_and_strips_or_rewrites_hrefs() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let html = br#"<!doctype html><html><body>
        <math href="javascript:alert(0)">
            <style>&lt;img src="https://evil.test/mxss-leak" onerror="fetch('https://evil.test/xss')"&gt; a { background: url(&#x68;ttps://evil.test/math-css.png); }</style>
            <mtext href="javascript:alert(1)">click</mtext>
            <mi xlink:href="https://evil.test/math-out">out</mi>
            <mn href="https://example.test/sub/next.html#m">in</mn>
        </math>
    </body></html>"#;

    let out = String::from_utf8(
        sanitizer
            .rewrite_document(
                html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();

    assert!(
        !out.contains("<img"),
        "decoded <math><style> emitted raw <img tag (mXSS): {out}"
    );
    assert!(
        out.contains("&lt;img"),
        "<math><style> should emit via ContentType::Text: {out}"
    );
    assert!(
        !out.contains("evil.test/math-css.png"),
        "entity-encoded CSS URL inside <math><style> leaked: {out}"
    );
    assert!(
        !out.contains("javascript:"),
        "MathML javascript: href survived: {out}"
    );
    assert!(
        !out.contains(r#"xlink:href="https://evil.test/math-out""#),
        "MathML external xlink:href survived: {out}"
    );
    assert!(
        out.contains(r#"href="pages/example.test/sub/next.html#m""#),
        "captured MathML href should be rewritten: {out}"
    );

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/math-css.png"),
        "expected math-css.png in missing report: {report:?}"
    );
    assert!(
        report.iter().any(|m| m.url == "javascript:alert(1)"
            && m.reason == StaticMissingReason::ActiveCodeRemoved),
        "expected MathML javascript: href in missing report: {report:?}"
    );
    assert!(
        report.iter().any(|m| m.url == "https://evil.test/math-out"),
        "expected MathML external href in missing report: {report:?}"
    );
}

#[test]
fn standalone_svg_prefixed_style_cdata_with_gt_and_self_closing_xhtml_meta_link() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let svg = br#"<?xml version="1.0" encoding="UTF-8"?>
<svg:svg xmlns:svg="http://www.w3.org/2000/svg" xmlns:xhtml="http://www.w3.org/1999/xhtml">
  <xhtml:meta http-equiv="refresh" content="0;url=https://evil.test/svg-meta"/>
  <xhtml:link rel="preconnect" href="https://evil.test/svg-link"/>
  <svg:style><![CDATA[/* > </svg:style> */ svg > rect { fill: url("https://evil.test/cdata-break.png"); }]]></svg:style>
  <svg:rect id="keep-after-self-closing" width="10" height="10"/>
</svg:svg>"#;

    let out = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg,
                "https://example.test/sub/cdata.svg",
                "assets/example.test/sub/cdata.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();

    assert!(
        !out.contains("evil.test/cdata-break.png"),
        "CDATA URL after > leaked: {out}"
    );
    assert!(
        !out.contains("evil.test/svg-meta") && !out.contains("xhtml:meta"),
        "xhtml:meta survived: {out}"
    );
    assert!(
        !out.contains("evil.test/svg-link") && !out.contains("xhtml:link"),
        "xhtml:link survived: {out}"
    );
    assert!(
        out.contains("svg &gt; rect"),
        "benign child combinator > inside CDATA should be preserved as &gt;: {out}"
    );
    assert!(
        out.contains("&lt;/svg:style&gt;"),
        "hostile </svg:style> inside CDATA should stay text-escaped: {out}"
    );
    assert!(
        out.contains(r#"<svg:rect id="keep-after-self-closing""#),
        "self-closing xhtml:meta/xhtml:link must not truncate trailing SVG siblings: {out}"
    );

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/cdata-break.png"),
        "expected cdata-break.png in missing report: {report:?}"
    );
}

#[test]
fn html5_foreign_self_closing_annotation_xml_and_multilevel_breakout_sanitize_style() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let svg_sc = br#"<!doctype html><html><body><svg/><style/>body{background:url("https://evil.test/sc-svg-style.png")}</style></body></html>"#;
    let out_svg_sc = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg_sc,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_svg_sc.contains("evil.test/sc-svg-style.png"),
        "F1a <svg/><style/> leaked CSS URL: {out_svg_sc}"
    );

    let math_sc = br#"<!doctype html><html><body><math/><style/>body{background:url("https://evil.test/sc-math-style.png")}</style></body></html>"#;
    let out_math_sc = String::from_utf8(
        sanitizer
            .rewrite_document(
                math_sc,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_math_sc.contains("evil.test/sc-math-style.png"),
        "F1b <math/><style/> leaked CSS URL: {out_math_sc}"
    );

    let ann_html = br#"<!doctype html><html><body><math><annotation-xml encoding="&#x74;ext/html"><style/>body{background:url("https://evil.test/ann-entity.png")}</style></annotation-xml></math></body></html>"#;
    let out_ann_html = String::from_utf8(
        sanitizer
            .rewrite_document(
                ann_html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_ann_html.contains("evil.test/ann-entity.png")
            && !out_ann_html.contains("<annotation-xml"),
        "F2a entity annotation-xml text/html leaked: {out_ann_html}"
    );

    let xhtml_ann = br#"<!doctype html><html><body><math><annotation-xml encoding="&#x61;pplication/xhtml+xml"><style/>body{background:url("https://evil.test/ann-xhtml.png")}</style></annotation-xml></math></body></html>"#;
    let xhtml_out = String::from_utf8(
        sanitizer
            .rewrite_document(
                xhtml_ann,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !xhtml_out.contains("evil.test/ann-xhtml.png") && !xhtml_out.contains("<annotation-xml"),
        "F2a entity annotation-xml xhtml+xml leaked: {xhtml_out}"
    );

    let double_svg = br#"<!doctype html><html><body><svg><svg><p><style/>body{background:url("https://evil.test/double-svg-p.png")}</style></body></html>"#;
    let out_double_svg = String::from_utf8(
        sanitizer
            .rewrite_document(
                double_svg,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_double_svg.contains("evil.test/double-svg-p.png"),
        "F2b <svg><svg><p><style/> leaked: {out_double_svg}"
    );

    let double_math = br#"<!doctype html><html><body><math><math><p><style/>body{background:url("https://evil.test/double-math-p.png")}</style></body></html>"#;
    let out_double_math = String::from_utf8(
        sanitizer
            .rewrite_document(
                double_math,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_double_math.contains("evil.test/double-math-p.png"),
        "F2b <math><math><p><style/> leaked: {out_double_math}"
    );

    let svg_math = br#"<!doctype html><html><body><svg><math><p><style/>body{background:url("https://evil.test/svg-math-p.png")}</style></body></html>"#;
    let out_svg_math = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg_math,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_svg_math.contains("evil.test/svg-math-p.png"),
        "F2b <svg><math><p><style/> leaked: {out_svg_math}"
    );

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/sc-svg-style.png"),
        "missing sc-svg-style.png: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/sc-math-style.png"),
        "missing sc-math-style.png: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/double-svg-p.png"),
        "missing double-svg-p.png: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/double-math-p.png"),
        "missing double-math-p.png: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/svg-math-p.png"),
        "missing svg-math-p.png: {report:?}"
    );
}

#[test]
fn mathml_mglyph_malignmark_select_xmp_and_foster_parent_mxss_strip_active_code() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    let f3_script = br#"<!doctype html><html><body><math><mtext><mglyph><title><p><script>fetch("https://evil.test/mglyph-xss")</script></title></mglyph></mtext></math></body></html>"#;
    let out_f3_script = String::from_utf8(
        sanitizer
            .rewrite_document(
                f3_script,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_f3_script.contains("<script") && !out_f3_script.contains("mglyph-xss"),
        "F3a <mglyph><title><p><script> survived: {out_f3_script}"
    );

    let f3_img = br#"<!doctype html><html><body><math><mtext><mglyph><title><img src="https://evil.test/mglyph-img.png" onerror="alert(1)"></title></mglyph></mtext></math></body></html>"#;
    let out_f3_img = String::from_utf8(
        sanitizer
            .rewrite_document(
                f3_img,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_f3_img.contains("onerror")
            && !out_f3_img.contains("src=\"https://evil.test/mglyph-img.png\""),
        "F3b <mglyph><title><img onerror> survived: {out_f3_img}"
    );

    let f3_malign = br#"<!doctype html><html><body><math><mi><malignmark><xmp><img src="https://evil.test/malign-img.png" onerror="alert(1)"></xmp></malignmark></mi></math></body></html>"#;
    let out_f3_malign = String::from_utf8(
        sanitizer
            .rewrite_document(
                f3_malign,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_f3_malign.contains("onerror")
            && !out_f3_malign.contains("<xmp")
            && !out_f3_malign.contains("src=\"https://evil.test/malign-img.png\""),
        "F3c <malignmark><xmp><img onerror> survived: {out_f3_malign}"
    );

    let f4_select = br#"<!doctype html><html><body><select><xmp><script>fetch("https://evil.test/select-xmp")</script></xmp></select></body></html>"#;
    let out_f4 = String::from_utf8(
        sanitizer
            .rewrite_document(
                f4_select,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_f4.contains("<script") && !out_f4.contains("select-xmp"),
        "F4 <select><xmp><script> survived: {out_f4}"
    );

    // Foster-parented `<mglyph>` inside `<math><mtext><table>` must be stripped
    // and re-sanitizing the serialized output must be idempotent (no mXSS).
    let foster = br#"<!doctype html><html><body><math><mtext><table><mglyph><style><!--</style><img title="--&gt;&lt;img src=&quot;https://evil.test/foster-mxss.png&quot; onerror=alert(1)&gt;"></style></mglyph></table></mtext></math></body></html>"#;
    let out_foster = String::from_utf8(
        sanitizer
            .rewrite_document(
                foster,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_foster.contains("<mglyph") && !out_foster.contains("onerror=alert(1)"),
        "foster-parented <mglyph> mXSS survived: {out_foster}"
    );

    let mut second_missing = MissingCollector::default();
    let reparsed_foster = String::from_utf8(
        sanitizer
            .rewrite_document(
                out_foster.as_bytes(),
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut second_missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !reparsed_foster.contains("<script") && !reparsed_foster.contains("onerror="),
        "reparsed foster-parented HTML introduced active markup: {reparsed_foster}"
    );

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/mglyph-img.png"),
        "missing mglyph-img.png: {report:?}"
    );
}

#[test]
fn html_style_combinators_mathml_link_xlink_template_shadowroot_and_reparse_idempotency() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    // P2 #1: HTML `<style>` inside `<svg><foreignObject>` and after `<math><p>` preserves `>`.
    // P2 #2: `<math><link>` strips `xlink:href="javascript:..."` while keeping safe `data:` href.
    // Declarative Shadow DOM: `<template shadowroot*>` strips `shadowroot*` and sanitizes contents.
    // Raw `<` inside HTML `<style>` is neutralized while preserving `>` combinators.
    let html = br#"<!doctype html><html><head>
        <style>/* <img src="x"> */ body > main::before { content: "</style><script>alert(1)</script>"; }</style>
    </head><body>
        <svg><foreignObject><style>body > p { color: red; }</style></foreignObject></svg>
        <math><p>hi</p><style>div > span { color: blue; }</style>
        <math><link rel="icon" href="data:image/png;base64,AA==" xlink:href="javascript:alert(1)"></math>
        <div><template shadowrootmode="open" shadowrootdelegatesfocus shadowrootclonable><script>fetch("https://evil.test/dsd-script")</script><img src="https://evil.test/dsd-img.png" onerror="alert(1)"><style>p { background: url("https://evil.test/dsd-css.png"); }</style><p>SafeDSD</p></template></div>
    </body></html>"#;

    let out = String::from_utf8(
        sanitizer
            .rewrite_document(
                html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();

    assert!(
        out.contains("body > p { color: red; }") && !out.contains("body &gt; p"),
        "P2 #1 foreignObject HTML <style> corrupted >: {out}"
    );
    assert!(
        out.contains("div > span { color: blue; }") && !out.contains("div &gt; span"),
        "P2 #1 post-<math><p> HTML <style> corrupted >: {out}"
    );
    assert!(
        out.contains("body > main::before") && !out.contains("<script"),
        "HTML <style> raw < neutralization broke combinator or leaked script: {out}"
    );
    assert!(
        !out.contains("javascript:") && !out.contains("xlink:href"),
        "P2 #2 <math><link xlink:href=javascript:...> survived: {out}"
    );
    assert!(
        out.contains(r#"href="data:image/png;base64,AA==""#),
        "P2 #2 safe data: href on <math><link> should remain: {out}"
    );
    assert!(
        !out.contains("shadowrootmode")
            && !out.contains("shadowrootdelegatesfocus")
            && !out.contains("shadowrootclonable"),
        "Declarative Shadow DOM shadowroot* attrs survived: {out}"
    );
    assert!(
        !out.contains("dsd-script")
            && !out.contains("onerror")
            && !out.contains("src=\"https://evil.test/dsd-img.png\"")
            && !out.contains("evil.test/dsd-css.png"),
        "<template> content vectors survived: {out}"
    );
    assert!(
        out.contains("<p>SafeDSD</p>"),
        "benign <template> content should survive: {out}"
    );

    // Reparse idempotency: sanitizing the already-sanitized `<style>` document a second
    // time must not break out of `<style>` or introduce active tags.
    let mut second_missing = MissingCollector::default();
    let reparsed = String::from_utf8(
        sanitizer
            .rewrite_document(
                out.as_bytes(),
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut second_missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !reparsed.contains("<script")
            && reparsed.contains("body > p { color: red; }")
            && reparsed.contains("body > main::before"),
        "reparse idempotency check failed: {reparsed}"
    );

    let report = missing.into_vec();
    assert!(
        report.iter().any(|m| m.url == "javascript:alert(1)"
            && m.reason == StaticMissingReason::ActiveCodeRemoved),
        "missing MathML link javascript: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/dsd-img.png"),
        "missing dsd-img.png: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/dsd-css.png"),
        "missing dsd-css.png: {report:?}"
    );
}

#[test]
fn standalone_svg_dtd_comment_quote_general_ref_style_and_malformed_xml_fail_closed() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    // F5: XML DTD internal subset containing a single quote inside a comment
    // must not desync `<svg:style><![CDATA[...]]>` sanitization.
    let f5_svg = br#"<?xml version="1.0"?><!DOCTYPE svg [ <!-- ' --> ]><svg:svg xmlns:svg="http://www.w3.org/2000/svg"><svg:style><![CDATA[/* > </svg:style> */ svg > rect { fill: url("https://evil.test/dtd-cdata-bypass.png"); }]]></svg:style><!-- ' --></svg:svg>"#;
    let out_f5 = String::from_utf8(
        sanitizer
            .rewrite_document(
                f5_svg,
                "https://example.test/sub/f5.svg",
                "assets/example.test/sub/f5.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_f5.contains("<!DOCTYPE")
            && !out_f5.contains("evil.test/dtd-cdata-bypass.png")
            && out_f5.contains("svg &gt; rect")
            && out_f5.contains("&lt;/svg:style&gt;"),
        "F5 DTD comment-quote CDATA bypass: {out_f5}"
    );

    // Numeric `GeneralRef` (`&#117;`) inside `<svg:style>` must decode before CSS rewriting.
    let gref_svg = br#"<?xml version="1.0"?><svg:svg xmlns:svg="http://www.w3.org/2000/svg"><svg:style>rect { fill: &#117;rl("https://evil.test/svg-gref.png"); }</svg:style></svg:svg>"#;
    let out_gref = String::from_utf8(
        sanitizer
            .rewrite_document(
                gref_svg,
                "https://example.test/sub/gref.svg",
                "assets/example.test/sub/gref.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_gref.contains("evil.test/svg-gref.png"),
        "GeneralRef &#117; inside <svg:style> leaked: {out_gref}"
    );

    // Ill-formed standalone SVG XML must fail closed to an inert empty `<svg/>`.
    let inert = r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    let mismatched =
        br#"<svg xmlns="http://www.w3.org/2000/svg"><g><script>alert(1)</script></svg>"#;
    let out_mismatched = String::from_utf8(
        sanitizer
            .rewrite_document(
                mismatched,
                "https://example.test/sub/bad1.svg",
                "assets/example.test/sub/bad1.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_mismatched, inert);

    let unclosed_style =
        br#"<svg xmlns="http://www.w3.org/2000/svg"><style>rect { fill: url(https://evil.test/unclosed.png); }"#;
    let out_unclosed = String::from_utf8(
        sanitizer
            .rewrite_document(
                unclosed_style,
                "https://example.test/sub/bad2.svg",
                "assets/example.test/sub/bad2.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_unclosed, inert);

    let garbage = b"not xml at all";
    let out_garbage = String::from_utf8(
        sanitizer
            .rewrite_document(
                garbage,
                "https://example.test/sub/bad3.svg",
                "assets/example.test/sub/bad3.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_garbage, inert);

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/dtd-cdata-bypass.png"),
        "missing dtd-cdata-bypass.png: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/svg-gref.png"),
        "missing svg-gref.png: {report:?}"
    );
}

#[test]
fn foreign_missing_badges_and_foreign_links_prevent_breakout_and_preserve_math_style() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();

    // F1 Repro 1a (quirks mode): `<svg><a>` missing badge must not inject `<span>`
    // and foreign `<link rel="stylesheet" href="data:...">` must be stripped.
    let svg_a_html = br#"<html><body><svg><a href="https://evil.test/trigger">x</a><link rel="stylesheet" href="data:image/png,@import url('https://evil.test/svg-badge-link.css');"></svg></body></html>"#;
    let out_svg_a = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg_a_html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_svg_a.contains("goodfetch-missing-badge") && !out_svg_a.contains("<span"),
        "HTML <span> badge leaked into <svg>: {out_svg_a}"
    );
    assert!(
        out_svg_a.contains(r#"data-goodfetch-missing="https://evil.test/trigger""#)
            && out_svg_a.contains(r#"aria-disabled="true""#),
        "missing markers should remain on <svg><a>: {out_svg_a}"
    );
    assert!(
        !out_svg_a.contains("svg-badge-link.css")
            && !out_svg_a.contains("data:image/png,@import")
            && !out_svg_a.contains(r#"rel="stylesheet""#),
        "foreign <svg><link rel=stylesheet href=data:...> survived: {out_svg_a}"
    );
    let mut reparse_missing_a = MissingCollector::default();
    let reparsed_svg_a = String::from_utf8(
        sanitizer
            .rewrite_document(
                out_svg_a.as_bytes(),
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut reparse_missing_a,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        reparse_missing_a.into_vec().is_empty() && !reparsed_svg_a.contains("svg-badge-link.css"),
        "reparse of sanitized <svg><a> was not idempotent: {reparsed_svg_a}"
    );

    // P1 inline `<svg>` truncation: missing `<svg><a>` must not evict sibling `<rect>`.
    let svg_rect_html = br#"<!doctype html><html><body><svg><a href="https://evil.test/svg-trunc">x</a><rect id="kept-rect" width="4" height="4"/></svg></body></html>"#;
    let out_svg_rect = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg_rect_html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_svg_rect.contains("<span")
            && out_svg_rect
                .contains(r#"</a><rect id="kept-rect" width="4" height="4"></rect></svg>"#),
        "missing <svg><a> evicted or truncated sibling <rect>: {out_svg_rect}"
    );

    // F1 Repro 1b (quirks mode): `<math><mi>` missing badge + foreign `<link>`.
    let math_mi_html = br#"<html><body><math><mi href="https://evil.test/math-trigger">x</mi><link rel="stylesheet" href="data:image/png,@import url('https://evil.test/math-badge-link.css');"></math></body></html>"#;
    let out_math_mi = String::from_utf8(
        sanitizer
            .rewrite_document(
                math_mi_html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_math_mi.contains("goodfetch-missing-badge") && !out_math_mi.contains("<span"),
        "HTML <span> badge leaked into <math>: {out_math_mi}"
    );
    assert!(
        out_math_mi.contains(r#"data-goodfetch-missing="https://evil.test/math-trigger""#)
            && out_math_mi.contains(r#"aria-disabled="true""#),
        "missing markers should remain on <math><mi>: {out_math_mi}"
    );
    assert!(
        !out_math_mi.contains("math-badge-link.css")
            && !out_math_mi.contains("data:image/png,@import"),
        "foreign <math><link rel=stylesheet href=data:...> survived: {out_math_mi}"
    );
    let mut reparse_missing_b = MissingCollector::default();
    let _reparsed_math_mi = sanitizer
        .rewrite_document(
            out_math_mi.as_bytes(),
            "https://example.test/sub/page.html",
            "index.html",
            &ns,
            DocumentKind::Html,
            &mut reparse_missing_b,
        )
        .unwrap();
    assert!(
        reparse_missing_b.into_vec().is_empty(),
        "reparse of sanitized <math><mi> recorded unexpected missing items"
    );

    // F1 Repro 1c (quirks mode): `<svg><iframe>` missing badge + foreign `<link>`.
    let svg_iframe_html = br#"<html><body><svg><iframe src="https://evil.test/frame-trigger"></iframe><link rel="stylesheet" href="data:image/png,@import url('https://evil.test/svg-iframe-link.css');"></svg></body></html>"#;
    let out_svg_iframe = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg_iframe_html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_svg_iframe.contains("goodfetch-missing-badge") && !out_svg_iframe.contains("<span"),
        "HTML <span> badge leaked into <svg><iframe>: {out_svg_iframe}"
    );
    assert!(
        out_svg_iframe.contains(r#"data-goodfetch-missing="https://evil.test/frame-trigger""#),
        "missing marker should remain on <svg><iframe>: {out_svg_iframe}"
    );
    assert!(
        !out_svg_iframe.contains("svg-iframe-link.css")
            && !out_svg_iframe.contains("data:image/png,@import"),
        "foreign <svg><link> after <iframe> survived: {out_svg_iframe}"
    );

    // F1 P1 (standards mode): `<math><mi href="...">` followed by `<style>body > p</style>`
    // must not inject a breakout `<span>` that ejects `<style>` into HTML RAWTEXT.
    let math_style_html = br#"<!doctype html><html><body><math><mi href="https://evil.test/math-style-trigger">x</mi><style>body > p { color: red; }</style></math></body></html>"#;
    let out_math_style = String::from_utf8(
        sanitizer
            .rewrite_document(
                math_style_html,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_math_style.contains("goodfetch-missing-badge") && !out_math_style.contains("<span"),
        "HTML <span> badge broke out of <math> before <style>: {out_math_style}"
    );
    assert!(
        out_math_style.contains("</mi><style>body &gt; p { color: red; }</style></math>"),
        "<math><style> should remain directly inside <math>: {out_math_style}"
    );
    let mut reparse_missing_style = MissingCollector::default();
    let reparsed_math_style = String::from_utf8(
        sanitizer
            .rewrite_document(
                out_math_style.as_bytes(),
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut reparse_missing_style,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        reparse_missing_style.into_vec().is_empty()
            && reparsed_math_style
                .contains("</mi><style>body &gt; p { color: red; }</style></math>"),
        "reparse of <math><mi><style> was not idempotent: {reparsed_math_style}"
    );
}

#[test]
fn svg_animate_color_stripped_and_root_stripped_or_prolog_cdata_fail_closed() {
    let ns = sample_namespace();
    let work = CountedWork::default();
    let sanitizer = HtmlSanitizer::new(&work);
    let mut missing = MissingCollector::default();
    let inert = r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;

    // P2 #1: `<animateColor>` stripped in both HTML and standalone SVG.
    let html_ac = br#"<!doctype html><html><body><svg><rect width="10" height="10"><animateColor attributeName="fill" to="url(https://evil.test/ac-html.svg#g)" dur="1s" fill="freeze"/><animateColor attributeName="href" to="https://evil.test/ac-html-href.png"/></rect></svg></body></html>"#;
    let out_html_ac = String::from_utf8(
        sanitizer
            .rewrite_document(
                html_ac,
                "https://example.test/sub/page.html",
                "index.html",
                &ns,
                DocumentKind::Html,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_html_ac.to_ascii_lowercase().contains("animatecolor")
            && !out_html_ac.contains("ac-html.svg")
            && !out_html_ac.contains("ac-html-href.png"),
        "HTML <animateColor> survived: {out_html_ac}"
    );

    let svg_ac = br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10"><animateColor attributeName="fill" to="url(https://evil.test/ac-svg.svg#g)" dur="1s" fill="freeze"/><animateColor attributeName="href" to="https://evil.test/ac-svg-href.png"/></rect></svg>"#;
    let out_svg_ac = String::from_utf8(
        sanitizer
            .rewrite_document(
                svg_ac,
                "https://example.test/sub/ac.svg",
                "assets/example.test/sub/ac.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert!(
        !out_svg_ac.to_ascii_lowercase().contains("animatecolor")
            && !out_svg_ac.contains("ac-svg.svg")
            && !out_svg_ac.contains("ac-svg-href.png"),
        "standalone SVG <animateColor> survived: {out_svg_ac}"
    );

    // P2 #2: standalone SVG whose root element is stripped fails closed to `INERT_SVG`.
    let stripped_root =
        br#"<?xml version="1.0"?><script xmlns="http://www.w3.org/2000/svg">alert(1)</script>"#;
    let out_stripped_root = String::from_utf8(
        sanitizer
            .rewrite_document(
                stripped_root,
                "https://example.test/sub/root.svg",
                "assets/example.test/sub/root.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_stripped_root, inert);

    // P2 #3: standalone SVG CDATA, non-whitespace text, or entity ref outside root fails closed.
    let prolog_cdata = br#"<![CDATA[oops]]><svg xmlns="http://www.w3.org/2000/svg"/>"#;
    let out_prolog_cdata = String::from_utf8(
        sanitizer
            .rewrite_document(
                prolog_cdata,
                "https://example.test/sub/cdata.svg",
                "assets/example.test/sub/cdata.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_prolog_cdata, inert);

    let prolog_text = br#"oops<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    let out_prolog_text = String::from_utf8(
        sanitizer
            .rewrite_document(
                prolog_text,
                "https://example.test/sub/text.svg",
                "assets/example.test/sub/text.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_prolog_text, inert);

    let prolog_ref = br#"&#65;<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    let out_prolog_ref = String::from_utf8(
        sanitizer
            .rewrite_document(
                prolog_ref,
                "https://example.test/sub/ref.svg",
                "assets/example.test/sub/ref.svg",
                &ns,
                DocumentKind::Svg,
                &mut missing,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(out_prolog_ref, inert);

    let report = missing.into_vec();
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/ac-html-href.png"
                && m.reason == StaticMissingReason::ActiveCodeRemoved),
        "missing HTML animateColor href: {report:?}"
    );
    assert!(
        report
            .iter()
            .any(|m| m.url == "https://evil.test/ac-svg-href.png"
                && m.reason == StaticMissingReason::ActiveCodeRemoved),
        "missing SVG animateColor href: {report:?}"
    );
}
