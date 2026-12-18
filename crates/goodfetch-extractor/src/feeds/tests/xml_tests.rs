use encoding_rs::SHIFT_JIS;
use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::convert::{ConvertEncodingSource, ConvertInvalidReason};
use serde_json::json;

use super::feed_budget;
use crate::bounded_io::{ExpansionBudget, ExpansionLimits};
use crate::convert_error::ConvertError;
use crate::feeds::{
    ATOM_CONTENT_TYPE, FeedKind, FeedNodeSelector, RSS_CONTENT_TYPE, XmlOptions,
    default_feed_limits, parse_xml_feed,
};

#[test]
fn xml_rss_atom_and_sitemap_feeds_parse_with_metadata_cdata_namespaces_and_order() {
    let work = CountedWork::default();

    // RSS 2.0 with CDATA, namespaces, attributes, repeated categories, nested author
    let rss = br#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <channel>
    <title>Goodfetch News</title>
    <description>Feed updates</description>
    <language>en-US</language>
    <item>
      <title>First &amp; Best</title>
      <link>https://example.com/1</link>
      <guid isPermaLink="false">id-1</guid>
      <dc:creator>Ada</dc:creator>
      <category>rust</category>
      <category>crawl</category>
      <description><![CDATA[<p>Body & raw</p>]]></description>
    </item>
    <item>
      <title>Second</title>
      <link>https://example.com/2</link>
    </item>
  </channel>
</rss>"#;
    let mut b_rss = feed_budget(rss.len());
    let doc_rss =
        parse_xml_feed(rss, &XmlOptions::default(), &mut b_rss, &work).expect("valid RSS");
    assert_eq!(doc_rss.kind, FeedKind::XmlRss);
    assert_eq!(doc_rss.content_type, RSS_CONTENT_TYPE);
    assert_eq!(doc_rss.title.as_deref(), Some("Goodfetch News"));
    assert_eq!(doc_rss.description.as_deref(), Some("Feed updates"));
    assert_eq!(doc_rss.lang.as_deref(), Some("en-US"));
    assert_eq!(doc_rss.records.len(), 2);

    let r0 = &doc_rss.records[0];
    assert_eq!(r0.occurrence_index, 1);
    assert_eq!(r0.source_order, 0);
    assert_eq!(r0.node_path.as_deref(), Some("rss/channel/item"));
    assert_eq!(r0.fields["title"], json!("First & Best"));
    assert_eq!(
        r0.fields["guid"],
        json!({"@isPermaLink": "false", "#text": "id-1"})
    );
    assert_eq!(r0.fields["dc:creator"], json!("Ada"));
    assert_eq!(r0.fields["category"], json!(["rust", "crawl"]));
    assert_eq!(r0.fields["description"], json!("<p>Body & raw</p>"));
    assert!(doc_rss.markdown.contains("# Goodfetch News"));
    assert!(doc_rss.markdown.contains("## First & Best"));

    // Atom 1.0 with adjacent identical entries retaining distinct occurrence identity
    let atom = br#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="fr">
  <title>Journal</title>
  <subtitle>Daily notes</subtitle>
  <entry>
    <title>Same Entry</title>
    <link rel="alternate" href="https://example.com/a"/>
    <author><name>Camille</name><email>c@example.com</email></author>
  </entry>
  <entry>
    <title>Same Entry</title>
    <link rel="alternate" href="https://example.com/a"/>
    <author><name>Camille</name><email>c@example.com</email></author>
  </entry>
</feed>"#;
    let mut b_atom = feed_budget(atom.len());
    let doc_atom =
        parse_xml_feed(atom, &XmlOptions::default(), &mut b_atom, &work).expect("valid Atom");
    assert_eq!(doc_atom.kind, FeedKind::XmlAtom);
    assert_eq!(doc_atom.content_type, ATOM_CONTENT_TYPE);
    assert_eq!(doc_atom.lang.as_deref(), Some("fr"));
    assert_eq!(doc_atom.records.len(), 2);
    assert_eq!(doc_atom.records[0].occurrence_index, 1);
    assert_eq!(doc_atom.records[1].occurrence_index, 2);
    assert_eq!(doc_atom.records[0].fields, doc_atom.records[1].fields);
    assert_eq!(
        doc_atom.records[0].fields["author"],
        json!({"name": "Camille", "email": "c@example.com"})
    );
    assert_eq!(
        doc_atom.records[0].fields["link"],
        json!({"@rel": "alternate", "@href": "https://example.com/a"})
    );

    // XML Sitemap
    let sitemap = br#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/p1</loc><priority>0.8</priority></url>
  <url><loc>https://example.com/p2</loc><priority>0.5</priority></url>
</urlset>"#;
    let mut b_sm = feed_budget(sitemap.len());
    let doc_sm =
        parse_xml_feed(sitemap, &XmlOptions::default(), &mut b_sm, &work).expect("valid sitemap");
    assert_eq!(doc_sm.kind, FeedKind::XmlSitemap);
    assert_eq!(doc_sm.records.len(), 2);
    assert_eq!(
        doc_sm.records[0].fields["loc"],
        json!("https://example.com/p1")
    );
    assert_eq!(
        doc_sm.records[1].fields["loc"],
        json!("https://example.com/p2")
    );
}

#[test]
fn xml_explicit_element_and_path_selectors_handle_nested_nodes() {
    let xml = br#"<catalog>
  <section name="a">
    <product sku="P1">
      <name>Bolt</name>
      <pricing><tier currency="EUR">12.50</tier></pricing>
    </product>
    <product sku="P1">
      <name>Bolt</name>
      <pricing><tier currency="EUR">12.50</tier></pricing>
    </product>
  </section>
  <archive>
    <product sku="OLD"><name>Legacy</name></product>
  </archive>
</catalog>"#;
    let work = CountedWork::default();

    // Path selector targets only `/catalog/section/product` (excludes `/catalog/archive/product`).
    let path_sel =
        FeedNodeSelector::parse("/catalog/section/product").expect("valid path selector");
    let mut b_path = feed_budget(xml.len());
    let doc_path = parse_xml_feed(
        xml,
        &XmlOptions {
            selector: path_sel,
            ..XmlOptions::default()
        },
        &mut b_path,
        &work,
    )
    .expect("path selection");
    assert_eq!(doc_path.kind, FeedKind::XmlGeneric);
    assert_eq!(doc_path.records.len(), 2);
    assert_eq!(doc_path.records[0].occurrence_index, 1);
    assert_eq!(doc_path.records[1].occurrence_index, 2);
    assert_eq!(
        doc_path.records[0].node_path.as_deref(),
        Some("catalog/section/product")
    );
    assert_eq!(doc_path.records[0].fields["@sku"], json!("P1"));
    assert_eq!(
        doc_path.records[0].fields["pricing"],
        json!({"tier": {"@currency": "EUR", "#text": "12.50"}})
    );

    // ElementName selector matches all 3 `<product>` elements in committed source order.
    let name_sel = FeedNodeSelector::parse("product").expect("valid name selector");
    let mut b_name = feed_budget(xml.len());
    let doc_name = parse_xml_feed(
        xml,
        &XmlOptions {
            selector: name_sel,
            ..XmlOptions::default()
        },
        &mut b_name,
        &work,
    )
    .expect("element name selection");
    assert_eq!(doc_name.records.len(), 3);
    assert_eq!(doc_name.records[2].fields["@sku"], json!("OLD"));

    // Invalid selectors fail closed.
    for bad in ["", "   ", "/", "/a//b", "bad selector", ":leading", "a:b:c"] {
        let err = FeedNodeSelector::parse(bad).expect_err(bad);
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::InvalidField,
                ..
            }
        ));
    }
}

#[test]
fn xml_honors_xml_declaration_encoding_and_utf16_bom() {
    let work = CountedWork::default();

    // XML declaration naming windows-1252 (passé = 0xE9)
    let win_xml = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><feed><entry><title>pass\xE9 &#x2603;</title></entry></feed>";
    let mut b1 = feed_budget(win_xml.len());
    let doc1 =
        parse_xml_feed(win_xml, &XmlOptions::default(), &mut b1, &work).expect("windows-1252 XML");
    assert_eq!(doc1.encoding.name, "windows-1252");
    assert_eq!(doc1.encoding.source, ConvertEncodingSource::Meta);
    assert_eq!(doc1.records[0].fields["title"], json!("passé ☃"));

    // XML declaration naming Shift_JIS (東京 = 0x93 0x8C 0x8B 0x9E)
    let sjis_xml = b"<?xml version=\"1.0\" encoding=\"shift_jis\"?><feed><entry><title>\x93\x8C\x8B\x9E</title></entry></feed>";
    let mut b2 = feed_budget(sjis_xml.len());
    let doc2 =
        parse_xml_feed(sjis_xml, &XmlOptions::default(), &mut b2, &work).expect("Shift_JIS XML");
    assert_eq!(doc2.encoding.name, "Shift_JIS");
    assert_eq!(doc2.encoding.source, ConvertEncodingSource::Meta);
    assert_eq!(doc2.records[0].fields["title"], json!("東京"));

    // UTF-16BE with BOM
    let mut utf16be = vec![0xFE, 0xFF];
    for unit in "<urlset><url><loc>https://example.com/€</loc></url></urlset>".encode_utf16() {
        utf16be.extend_from_slice(&unit.to_be_bytes());
    }
    let mut b3 = feed_budget(utf16be.len());
    let doc3 =
        parse_xml_feed(&utf16be, &XmlOptions::default(), &mut b3, &work).expect("UTF-16BE BOM");
    assert_eq!(doc3.encoding.name, "UTF-16BE");
    assert_eq!(doc3.encoding.source, ConvertEncodingSource::Bom);
    assert_eq!(
        doc3.records[0].fields["loc"],
        json!("https://example.com/€")
    );
}

#[test]
fn xml_refuses_xxe_dtd_billion_laughs_custom_entities_and_malformed_xml() {
    let work = CountedWork::default();

    let hostile_payloads: &[&[u8]] = &[
        br#"<?xml version="1.0"?><!DOCTYPE foo SYSTEM "http://evil.invalid/xxe.dtd"><foo/>"#,
        br#"<?xml version="1.0"?><!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;">]><lolz>&lol2;</lolz>"#,
        br#"<!ENTITY xxe SYSTEM "file:///etc/passwd"><root>&xxe;</root>"#,
        // Custom entity reference without DOCTYPE in text or attribute
        b"<feed><entry><title>&xxe;</title></entry></feed>",
        br#"<feed><entry><link href="&xxe;"/></entry></feed>"#,
        // Malformed XML cases
        b"",
        b"   ",
        b"<rss><channel><item><title>unclosed</item></channel></rss>",
        b"<rss><channel><item>",
        b"<a/><b/>",
        b"stray text <root/>",
        br#"<root><?xml version="1.0"?></root>"#,
    ];

    for payload in hostile_payloads {
        let mut budget = feed_budget(payload.len().max(1));
        let err = parse_xml_feed(payload, &XmlOptions::default(), &mut budget, &work)
            .expect_err("hostile or malformed XML must be refused");
        assert!(matches!(
            err,
            ConvertError::Invalid {
                reason: ConvertInvalidReason::UnreadableDocument,
                ..
            }
        ));
        assert_eq!(budget.depth(), 0, "depth must unwind cleanly on error");
    }

    // Shift_JIS-forced DTD must also be caught after decoding.
    let sjis_dtd = b"<!DOCTYPE x><root/>";
    let mut b_sjis = feed_budget(sjis_dtd.len());
    let err = parse_xml_feed(
        sjis_dtd,
        &XmlOptions {
            forced_encoding: Some(SHIFT_JIS),
            ..XmlOptions::default()
        },
        &mut b_sjis,
        &work,
    )
    .expect_err("DTD with forced Shift_JIS refused");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::UnreadableDocument,
            ..
        }
    ));
}

#[test]
fn xml_refuses_deep_nesting_dos_and_unwinds_budget_depth() {
    let work = CountedWork::default();

    // Exceeds caller budget max_depth = 4
    let nested_6 = "<a><b><c><d><e><f/></e></d></c></b></a>";
    let mut small_depth_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 4,
            ..default_feed_limits()
        },
        nested_6.len(),
    );
    let err = parse_xml_feed(
        nested_6.as_bytes(),
        &XmlOptions::default(),
        &mut small_depth_budget,
        &work,
    )
    .expect_err("depth 6 must fail under max_depth 4");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
    assert_eq!(small_depth_budget.depth(), 0);

    // Exceeds hard MAX_XML_DEPTH ceiling even if caller passes huge max_depth.
    let mut deep = String::new();
    for _ in 0..80 {
        deep.push_str("<n>");
    }
    deep.push_str("leaf");
    for _ in 0..80 {
        deep.push_str("</n>");
    }
    let mut huge_depth_budget = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 10_000,
            ..default_feed_limits()
        },
        deep.len(),
    );
    let err = parse_xml_feed(
        deep.as_bytes(),
        &XmlOptions::default(),
        &mut huge_depth_budget,
        &work,
    )
    .expect_err("depth 80 must fail under hard MAX_XML_DEPTH ceiling");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
    assert_eq!(huge_depth_budget.depth(), 0);
}

#[test]
fn xml_rdf_sitemap_index_and_entry_or_byte_limits() {
    let work = CountedWork::default();

    // RSS 1.0 (<RDF>)
    let rdf = br#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <channel><title>RDF Feed</title></channel>
  <item><title>Entry A</title><link>https://example.com/a</link></item>
  <item><title>Entry B</title><link>https://example.com/b</link></item>
</rdf:RDF>"#;
    let mut b_rdf = feed_budget(rdf.len());
    let doc_rdf =
        parse_xml_feed(rdf, &XmlOptions::default(), &mut b_rdf, &work).expect("valid RSS 1.0");
    assert_eq!(doc_rdf.kind, FeedKind::XmlRss);
    assert_eq!(doc_rdf.title.as_deref(), Some("RDF Feed"));
    assert_eq!(doc_rdf.records.len(), 2);
    assert_eq!(doc_rdf.records[1].fields["title"], json!("Entry B"));

    // XML Sitemap Index
    let sm_index = br#"<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>https://example.com/s1.xml</loc></sitemap>
  <sitemap><loc>https://example.com/s2.xml</loc></sitemap>
</sitemapindex>"#;
    let mut b_idx = feed_budget(sm_index.len());
    let doc_idx = parse_xml_feed(sm_index, &XmlOptions::default(), &mut b_idx, &work)
        .expect("valid sitemap index");
    assert_eq!(doc_idx.kind, FeedKind::XmlSitemap);
    assert_eq!(doc_idx.records.len(), 2);
    assert_eq!(
        doc_idx.records[0].fields["loc"],
        json!("https://example.com/s1.xml")
    );

    // XML max_entries refusal
    let mut b_cap = ExpansionBudget::new(
        ExpansionLimits {
            max_entries: 1,
            ..default_feed_limits()
        },
        sm_index.len(),
    );
    let err = parse_xml_feed(sm_index, &XmlOptions::default(), &mut b_cap, &work)
        .expect_err("XML max_entries exceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // XML per-member byte limit refusal
    let big_xml = format!(
        "<feed><entry><title>{}</title></entry></feed>",
        "z".repeat(200)
    );
    let mut b_bytes = ExpansionBudget::new(
        ExpansionLimits {
            max_member_bytes: 64,
            ..default_feed_limits()
        },
        big_xml.len(),
    );
    let err = parse_xml_feed(
        big_xml.as_bytes(),
        &XmlOptions::default(),
        &mut b_bytes,
        &work,
    )
    .expect_err("XML member byte limit exceeded");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));

    // Single deeply nested record renders beyond depth 32 (aligned with MAX_XML_DEPTH=64)
    // and enforces tight max_total_bytes incrementally per rendered line.
    let mut nested_40 = String::from("<feed><entry>");
    for _ in 0..38 {
        nested_40.push_str("<n>");
    }
    nested_40.push_str("deep-leaf");
    for _ in 0..38 {
        nested_40.push_str("</n>");
    }
    nested_40.push_str("</entry></feed>");

    let mut b_deep_ok = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 64,
            ..default_feed_limits()
        },
        nested_40.len(),
    );
    let doc_deep = parse_xml_feed(
        nested_40.as_bytes(),
        &XmlOptions::default(),
        &mut b_deep_ok,
        &work,
    )
    .expect("depth 40 XML renders cleanly under MAX_XML_DEPTH");
    assert!(doc_deep.markdown.contains("deep-leaf"));

    let mut b_tight = ExpansionBudget::new(
        ExpansionLimits {
            max_depth: 64,
            max_total_bytes: nested_40.len() + 200,
            max_ratio: 0,
            ..default_feed_limits()
        },
        nested_40.len(),
    );
    let err = parse_xml_feed(
        nested_40.as_bytes(),
        &XmlOptions::default(),
        &mut b_tight,
        &work,
    )
    .expect_err("tight total byte budget must stop deeply nested Markdown rendering");
    assert!(matches!(
        err,
        ConvertError::Invalid {
            reason: ConvertInvalidReason::LimitExceeded,
            ..
        }
    ));
}
