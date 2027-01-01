PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE attempt_errors (
            work_item TEXT NOT NULL,
            attempt INTEGER NOT NULL,
            code TEXT NOT NULL,
            message TEXT NOT NULL,
            details TEXT,
            PRIMARY KEY (work_item, attempt)
        ) STRICT;
CREATE TABLE batch_deliveries (
            delivery_seq INTEGER PRIMARY KEY,
            position INTEGER NOT NULL,
            crawl_request_id TEXT,
            outcome_position INTEGER,
            kind TEXT NOT NULL,
            attempt_superseded INTEGER NOT NULL DEFAULT 0,
            correlation_json TEXT NOT NULL,
            record_refs_json TEXT NOT NULL,
            chain_digest BLOB NOT NULL
        );
CREATE TABLE batch_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            owner_principal TEXT NOT NULL,
            owner_account_id TEXT,
            detached INTEGER NOT NULL DEFAULT 0,
            default_label TEXT NOT NULL DEFAULT 'page'
        );
CREATE TABLE batch_positions (
            position INTEGER PRIMARY KEY,
            input_url TEXT NOT NULL,
            correlation_json TEXT NOT NULL,
            crawl_request_id TEXT,
            duplicate_of_request_id TEXT,
            duplicate_proof_identity TEXT,
            refusal_reason TEXT,
            invalid_reason TEXT,
            latest_delivery_seq INTEGER
        );
CREATE TABLE bounds (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            max_depth INTEGER,
            max_requests INTEGER,
            max_url_length INTEGER,
            max_path_segments INTEGER,
            max_segment_repeats INTEGER,
            max_sitemap_nesting INTEGER,
            learning INTEGER NOT NULL
        ) STRICT;
INSERT INTO "bounds" VALUES(1,NULL,NULL,2083,20,2,5,1);
CREATE TABLE bounds_admitted (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            count INTEGER NOT NULL
        ) STRICT;
CREATE TABLE bounds_path_budgets (
            position INTEGER NOT NULL PRIMARY KEY,
            pattern TEXT NOT NULL,
            max_requests INTEGER NOT NULL
        ) STRICT;
CREATE TABLE bounds_path_counts (
            pattern TEXT NOT NULL PRIMARY KEY,
            admitted INTEGER NOT NULL,
            refused INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE bounds_refusals (
            setting TEXT NOT NULL PRIMARY KEY,
            count INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "bounds_refusals" VALUES('crawl.max_segment_repeats',1);
CREATE TABLE clean_up_switches (
        position INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
        from_version TEXT NOT NULL,
        to_version TEXT NOT NULL,
        published_at TEXT NOT NULL,
        switched_at TEXT NOT NULL
    ) STRICT;
CREATE TABLE code_free_declaration (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            declaration TEXT NOT NULL
        ) STRICT;
CREATE TABLE code_free_extraction (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            extraction TEXT NOT NULL
        ) STRICT;
INSERT INTO "code_free_extraction" VALUES(1,'{"formats":{"markdown":true},"follow":"none"}');
CREATE TABLE dataset_sequences (
            dataset TEXT NOT NULL PRIMARY KEY,
            last_record_number INTEGER NOT NULL DEFAULT 0,
            last_rejected_number INTEGER NOT NULL DEFAULT 0
        ) STRICT, WITHOUT ROWID;
CREATE TABLE datasets (
            name TEXT NOT NULL PRIMARY KEY,
            position INTEGER NOT NULL,
            schema TEXT,
            schema_hash TEXT,
            key TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "datasets" VALUES('pages',0,'{"$defs":{"BudgetReport":{"additionalProperties":false,"description":"Budget accounting for budgeted passage selection (`#4866`).","properties":{"max_tokens":{"arrived_in":"0.1","description":"Declared token budget.","format":"uint32","minimum":0,"type":"integer"},"omitted_passages":{"arrived_in":"0.1","description":"Eligible passages omitted because remaining budget was exhausted.","format":"uint32","minimum":0,"type":"integer"},"oversized_units":{"arrived_in":"0.1","description":"Required units that could not fit even alone inside `max_tokens`.","items":{"$ref":"#/$defs/OversizedUnit"},"type":"array"},"truncated":{"arrived_in":"0.1","description":"True when eligible passages were omitted after the budget filled up.","type":"boolean"},"used":{"$ref":"#/$defs/TokenCount","arrived_in":"0.1","description":"Total tokens across all returned chunks."}},"required":["max_tokens","used","truncated","omitted_passages"],"type":"object"},"Contacts":{"additionalProperties":false,"description":"The contacts the page shows, each value once, where it first appears.","properties":{"emails":{"arrived_in":"0.1","description":"Its e-mail addresses, from `mailto:` links and from text matching\nthe HTML Standard''s valid e-mail address syntax.","items":{"$ref":"#/$defs/Email"},"type":"array"},"phones":{"arrived_in":"0.1","description":"Its telephone numbers, from `tel:` links and from text.","items":{"$ref":"#/$defs/Phone"},"type":"array"},"social":{"arrived_in":"0.1","description":"Its social profiles, from links to the extractor''s list of networks.","items":{"$ref":"#/$defs/SocialProfile"},"type":"array"}},"required":["emails","phones","social"],"type":"object"},"DocumentOmission":{"additionalProperties":false,"description":"One recorded omission in a converted or read document.","properties":{"detail":{"arrived_in":"0.1","description":"Optional human-readable detail.","type":["string","null"]},"page":{"arrived_in":"0.1","description":"Original 1-based page number when tied to a page.","format":"uint32","minimum":0,"type":["integer","null"]},"reason":{"$ref":"#/$defs/DocumentOmissionReason","arrived_in":"0.1","description":"Typed reason for the omission."}},"required":["reason"],"type":"object"},"DocumentOmissionReason":{"description":"Why a document page or position omitted selectable text.","oneOf":[{"const":"blank_page","description":"The page is blank.","type":"string"},{"const":"scanned_no_selectable_text","description":"The page appears scanned with no selectable text layer.","type":"string"},{"const":"ocr_assets_unavailable","description":"Local OCR was requested but required local OCR assets are not available.","type":"string"},{"const":"unreadable_page","description":"The page stream or object structure could not be parsed.","type":"string"}]},"DocumentPage":{"additionalProperties":false,"description":"One page of a paginated document in original `1..=N` page order.","properties":{"layout":{"arrived_in":"0.1","description":"Positioned layout blocks in reading order when `layout` was requested.","items":{"$ref":"#/$defs/LayoutBlock"},"type":["array","null"]},"markdown":{"arrived_in":"0.1","description":"Per-page Markdown when `per_page_markdown` was requested and text exists.","type":["string","null"]},"omission_reason":{"anyOf":[{"$ref":"#/$defs/DocumentOmissionReason"},{"type":"null"}],"arrived_in":"0.1","description":"Explicit omission reason when this page has no selectable text."},"page":{"arrived_in":"0.1","description":"Original 1-based page number, never shifted by preceding omissions.","format":"uint32","minimum":0,"type":"integer"},"status":{"$ref":"#/$defs/DocumentPageStatus","arrived_in":"0.1","description":"Outcome classification for this page."},"text":{"arrived_in":"0.1","description":"Extracted text for this page when present.","type":["string","null"]}},"required":["page","status"],"type":"object"},"DocumentPageStatus":{"description":"Classification of one page in a paginated document (such as a PDF).","oneOf":[{"const":"text","description":"Selectable text was extracted from this page.","type":"string"},{"const":"blank","description":"Page contains no selectable text and no image/drawing content.","type":"string"},{"const":"scanned","description":"Page contains image or graphic content without selectable text.","type":"string"},{"const":"unreadable","description":"Page content stream or objects could not be read cleanly.","type":"string"}]},"DocumentTextStatus":{"description":"Overall selectable-text status of a non-HTML document such as a PDF.","oneOf":[{"const":"present","description":"At least one page yielded selectable text.","type":"string"},{"const":"insufficient_text","description":"No page yielded selectable text (for example all pages are blank or scanned).","type":"string"}]},"Email":{"additionalProperties":false,"description":"An e-mail address the page shows.","properties":{"text":{"arrived_in":"0.1","description":"The text it was read from: its `mailto:` link''s text, else the\naddress as the text writes it.","type":"string"},"value":{"arrived_in":"0.1","description":"The address.","type":"string"}},"required":["value","text"],"type":"object"},"ExtractionIdentity":{"additionalProperties":false,"description":"The extraction rules and version that produced a document''s canonical\nMarkdown before link numbering, ranking, or context repetition.","properties":{"clean_up_version":{"arrived_in":"0.1","description":"Clean-up rules version digest when cosmetic removal ran; omitted when none ran.","type":"string"},"content":{"$ref":"#/$defs/MarkdownContent","arrived_in":"0.1","description":"Markdown content slice (`main`, `full`, or `fit`)."},"extractor":{"arrived_in":"0.1","description":"Effective Extractor name (e.g. `dom_smoothie`, `trafilatura`, or plugin name).","type":"string"},"extractor_version":{"arrived_in":"0.1","description":"Extractor version string.","type":"string"},"id":{"arrived_in":"0.1","description":"Canonical stable identifier encoding extractor, version, content mode,\nreadability mode, rules version, and Clean-up rules version.","type":"string"},"main_content_source":{"$ref":"#/$defs/MainContentSource","arrived_in":"0.1","description":"Whether Main content came from the Extractor, supported fallback, full body, or none."},"readability":{"arrived_in":"0.1","description":"Effective readability attempt mode (`retry`, `single_attempt`, or `none`).","type":"string"},"rules_version":{"arrived_in":"0.1","description":"Passage and Markdown extraction rules version.","type":"string"}},"required":["id","extractor","extractor_version","content","readability","rules_version","main_content_source"],"type":"object"},"GridPosition":{"description":"0-based `(row, col)` coordinate in an expanded table grid.","properties":{"col":{"arrived_in":"0.1","description":"0-based expanded grid column index.","format":"uint32","minimum":0,"type":"integer"},"row":{"arrived_in":"0.1","description":"0-based expanded grid row index.","format":"uint32","minimum":0,"type":"integer"}},"required":["row","col"],"type":"object"},"Image":{"additionalProperties":false,"description":"An image of the page: an `<img src>`, in document order.","properties":{"alt":{"arrived_in":"0.1","description":"Its `alt`: empty for an image marked decorative, `null` when it has\nnone.","type":["string","null"]},"src":{"arrived_in":"0.1","description":"Its `src` as the document writes it.","type":"string"},"url":{"arrived_in":"0.1","description":"Its `src` resolved against the document''s base URL; `null` when it\ndoes not parse.","type":["string","null"]}},"required":["url","src","alt"],"type":"object"},"LayoutBlock":{"additionalProperties":false,"description":"One positioned text block on a document page in reading order.","properties":{"font_size_centipt":{"arrived_in":"0.1","description":"Font size in hundredths of a PDF point when known.","format":"uint32","minimum":0,"type":["integer","null"]},"height_centipt":{"arrived_in":"0.1","description":"Estimated block height in hundredths of a PDF point.","format":"uint32","minimum":0,"type":"integer"},"index":{"arrived_in":"0.1","description":"0-based reading-order index on the page.","format":"uint32","minimum":0,"type":"integer"},"kind":{"$ref":"#/$defs/LayoutBlockKind","arrived_in":"0.1","description":"Structural role of the block."},"page":{"arrived_in":"0.1","description":"1-based page number.","format":"uint32","minimum":0,"type":"integer"},"text":{"arrived_in":"0.1","description":"Block text content.","type":"string"},"width_centipt":{"arrived_in":"0.1","description":"Estimated block width in hundredths of a PDF point.","format":"uint32","minimum":0,"type":"integer"},"x_centipt":{"arrived_in":"0.1","description":"Left coordinate in hundredths of a PDF point (1 pt = 100 units).","format":"int32","type":"integer"},"y_centipt":{"arrived_in":"0.1","description":"Top-origin vertical coordinate in hundredths of a PDF point.","format":"int32","type":"integer"}},"required":["page","index","x_centipt","y_centipt","width_centipt","height_centipt","kind","text"],"type":"object"},"LayoutBlockKind":{"description":"Structural role of a positioned layout block on a document page.","oneOf":[{"const":"heading","description":"A heading-sized text block.","type":"string"},{"const":"paragraph","description":"A body text paragraph or line block.","type":"string"}]},"Link":{"additionalProperties":false,"description":"A link of the page: an `<a href>` or `<area href>`, in document order.","properties":{"href":{"arrived_in":"0.1","description":"Its `href` as the document writes it, its character references\ndecoded.","type":"string"},"rel":{"arrived_in":"0.1","description":"The tokens of its `rel`, as written; empty when it has none.","items":{"type":"string"},"type":"array"},"text":{"arrived_in":"0.1","description":"Its text, white space collapsed.","type":"string"},"url":{"arrived_in":"0.1","description":"Its `href` resolved against the document''s base URL by the WHATWG\nURL Standard; `null` when it does not parse.","type":["string","null"]}},"required":["url","href","text","rel"],"type":"object"},"MainContent":{"description":"Whether the extractor found the document''s main content.","oneOf":[{"const":"found","description":"It found it.","type":"string"},{"const":"none","description":"The document has none: the formats read from it are empty, a value\nand never the whole page in its place.","type":"string"}]},"MainContentSource":{"description":"Which source produced the extracted Markdown content for an extraction.","oneOf":[{"const":"extractor","description":"The chosen built-in or plugin Extractor found Main content.","type":"string"},{"const":"fallback","description":"The Extractor found nothing, so the supported landmarks fallback\nsupplied Main content.","type":"string"},{"const":"full","description":"Whole cleaned body (`content: \"full\"`).","type":"string"},{"const":"none","description":"The document has no Main content (`main_content: \"none\"`).","type":"string"}]},"MarkdownContent":{"description":"How much of the page a Markdown format holds.","oneOf":[{"const":"main","description":"The main content the extractor finds, the default.","type":"string"},{"const":"full","description":"The whole body, after the Clean-up rules.","type":"string"},{"const":"fit","description":"The main content without its link-dense blocks (more than half\ntheir text in links), its image-only blocks and the navigation\nlists the document repeats: the \"fit\" of `Crawl4AI`.","type":"string"}]},"Media":{"additionalProperties":false,"description":"A media source of the page: a `<video src>`, an `<audio src>` or a\n`<source src>` of either, in document order.","properties":{"kind":{"$ref":"#/$defs/MediaKind","arrived_in":"0.1","description":"Whether it plays video or audio."},"src":{"arrived_in":"0.1","description":"Its `src` as the document writes it.","type":"string"},"type":{"arrived_in":"0.1","description":"Its `type`, the MIME type a `<source>` declares; `null` when it has\nnone.","type":["string","null"]},"url":{"arrived_in":"0.1","description":"Its `src` resolved against the document''s base URL; `null` when it\ndoes not parse.","type":["string","null"]}},"required":["url","src","kind","type"],"type":"object"},"MediaKind":{"description":"Whether a media source plays video or audio.","oneOf":[{"const":"video","description":"A `<video>`''s, its own `src` or one of its `<source>`s.","type":"string"},{"const":"audio","description":"An `<audio>`''s, its own `src` or one of its `<source>`s.","type":"string"}]},"MetaTag":{"additionalProperties":false,"description":"One `<meta>` tag of a vocabulary, Open Graph''s or Twitter''s, in\ndocument order: a property a page writes more than once, such as\n`og:image`, is listed once per tag.","properties":{"content":{"arrived_in":"0.1","description":"Its `content`.","type":"string"},"property":{"arrived_in":"0.1","description":"Its `property`, else its `name`, as written, such as `og:title`.","type":"string"}},"required":["property","content"],"type":"object"},"Metadata":{"additionalProperties":false,"description":"The page''s metadata, each value as the document writes it.","properties":{"canonical":{"arrived_in":"0.1","description":"Its `<link rel=\"canonical\">`''s `href` resolved against the base URL;\n`null` when it has none or it does not parse.","type":["string","null"]},"description":{"arrived_in":"0.1","description":"Its `<meta name=\"description\">`''s content; `null` when it has none.","type":["string","null"]},"json_ld":{"arrived_in":"0.1","description":"Each `<script type=\"application/ld+json\">` block that parses, as\nJSON, in document order.","items":true,"type":"array"},"lang":{"arrived_in":"0.1","description":"Its root element''s `lang`; `null` when it has none.","type":["string","null"]},"meta":{"additionalProperties":{"type":"string"},"arrived_in":"0.1","description":"Its `<meta name>` tags other than Open Graph''s and Twitter''s, by name\nin lower case, the first of a name kept.","type":"object"},"microdata":{"arrived_in":"0.1","description":"Its top-level microdata items, in tree order.","items":{"$ref":"#/$defs/MicrodataItem"},"type":"array"},"open_graph":{"arrived_in":"0.1","description":"Its Open Graph tags: every `<meta property>` not named `twitter:`,\nand every `<meta name>` named `og:`.","items":{"$ref":"#/$defs/MetaTag"},"type":"array"},"title":{"arrived_in":"0.1","description":"Its first `<title>`''s text, white space collapsed; `null` when it\nhas none.","type":["string","null"]},"twitter":{"arrived_in":"0.1","description":"Its Twitter tags, those named `twitter:`.","items":{"$ref":"#/$defs/MetaTag"},"type":"array"}},"required":["title","description","canonical","lang","open_graph","twitter","json_ld","microdata","meta"],"type":"object"},"MicrodataItem":{"additionalProperties":false,"description":"A microdata item (the HTML Standard''s microdata), as its JSON\nconversion writes it, with every field given.","properties":{"id":{"arrived_in":"0.1","description":"Its `itemid`, resolved against the document''s base URL; `null` when\nit has none or it does not parse.","type":["string","null"]},"properties":{"additionalProperties":{"items":{"$ref":"#/$defs/MicrodataValue"},"type":"array"},"arrived_in":"0.1","description":"Its properties, by name, each name''s values in tree order.","type":"object"},"type":{"arrived_in":"0.1","description":"Its `itemtype` tokens; empty when it has none.","items":{"type":"string"},"type":"array"}},"required":["type","id","properties"],"type":"object"},"MicrodataValue":{"anyOf":[{"description":"Text: the element''s content, value or resolved URL, as the HTML\nStandard reads each element.","type":"string"},{"$ref":"#/$defs/MicrodataItem","description":"An item, the element having `itemscope`."}],"description":"The value of a microdata property: text, or an item of its own."},"OversizedUnit":{"additionalProperties":false,"description":"A required unit that could not fit even alone inside `max_tokens` (`#4866`).","properties":{"citation":{"$ref":"#/$defs/PassageRef","arrived_in":"0.1","description":"Citation of the unit that exceeded the budget."},"max_tokens":{"arrived_in":"0.1","description":"Declared token budget that was exceeded.","format":"uint32","minimum":0,"type":"integer"},"required":{"$ref":"#/$defs/TokenCount","arrived_in":"0.1","description":"Token count required for this unit with repeated labels and context."}},"required":["citation","required","max_tokens"],"type":"object"},"Passage":{"additionalProperties":false,"description":"One passage of the document''s canonical extraction, carrying its verifiable\ncitation, heading hierarchy, optional page number, and exact excerpt.","properties":{"citation":{"$ref":"#/$defs/PassageRef","arrived_in":"0.1","description":"Verifiable citation reference for this exact occurrence."},"excerpt":{"arrived_in":"0.1","description":"Exact UTF-8 slice at `[citation.start, citation.end)`.","type":"string"},"heading_path":{"arrived_in":"0.1","description":"Enclosing heading hierarchy from outermost to innermost.","items":{"type":"string"},"type":"array"},"kind":{"$ref":"#/$defs/PassageKind","arrived_in":"0.1","description":"Structural block kind."},"page":{"arrived_in":"0.1","description":"1-based page number when present.","format":"uint32","minimum":0,"type":"integer"},"score":{"arrived_in":"0.1","description":"Local relevance score in basis points (`0..=10000`) when ranked by a query.","format":"uint32","minimum":0,"type":"integer"}},"required":["citation","kind","heading_path","excerpt"],"type":"object"},"PassageChunk":{"additionalProperties":false,"description":"One complete, self-contained passage chunk under a declared token budget (`#4866`).","properties":{"citations":{"arrived_in":"0.1","description":"Verifiable canonical citations for every passage included in this chunk.","items":{"$ref":"#/$defs/PassageRef"},"type":"array"},"text":{"arrived_in":"0.1","description":"Final serialized Markdown chunk including repeated headings, table headers, code fences, separators, and numbered link references.","type":"string"},"token_count":{"$ref":"#/$defs/TokenCount","arrived_in":"0.1","description":"Token count of `text` (exact or labeled estimate)."}},"required":["text","citations","token_count"],"type":"object"},"PassageKind":{"description":"The structural kind of an extracted passage unit.","oneOf":[{"const":"heading","description":"An ATX heading when a section has no body block.","type":"string"},{"const":"paragraph","description":"A prose paragraph.","type":"string"},{"const":"code_block","description":"A fenced code block.","type":"string"},{"const":"table","description":"A GFM table.","type":"string"},{"const":"list","description":"A Markdown list.","type":"string"},{"const":"blockquote","description":"A Markdown blockquote.","type":"string"}]},"PassageRef":{"additionalProperties":false,"description":"Verifiable reference to one exact passage occurrence.","properties":{"end":{"arrived_in":"0.1","description":"End UTF-8 byte.","format":"uint64","minimum":0,"type":"integer"},"excerpt":{"arrived_in":"0.1","description":"Expected excerpt.","type":"string"},"extraction":{"arrived_in":"0.1","description":"Extraction id.","type":"string"},"page":{"arrived_in":"0.1","description":"1-based page.","format":"uint32","minimum":0,"type":"integer"},"source_sha256":{"arrived_in":"0.1","description":"Source SHA-256 hex.","type":"string"},"start":{"arrived_in":"0.1","description":"Start UTF-8 byte.","format":"uint64","minimum":0,"type":"integer"},"unit":{"$ref":"#/$defs/RangeUnit","arrived_in":"0.1","description":"Offset unit."}},"required":["source_sha256","extraction","start","end","unit"],"type":"object"},"Passages":{"additionalProperties":false,"description":"The passages extracted from one observation of a page, returned when\n`formats.passages` is requested.","properties":{"budget":{"$ref":"#/$defs/BudgetReport","arrived_in":"0.1","description":"Budget accounting when `selection.max_tokens` was supplied."},"chunks":{"arrived_in":"0.1","description":"Complete budgeted chunks when `selection.max_tokens` was supplied.","items":{"$ref":"#/$defs/PassageChunk"},"type":"array"},"extraction":{"$ref":"#/$defs/ExtractionIdentity","arrived_in":"0.1","description":"Extraction rules and version that produced the canonical Markdown."},"passages":{"arrived_in":"0.1","description":"Extracted passages in document order (or ranked order when a query is set).","items":{"$ref":"#/$defs/Passage"},"type":"array"},"source_sha256":{"arrived_in":"0.1","description":"Observed source document SHA-256 hex digest.","type":"string"},"unavailable_ranges":{"arrived_in":"0.1","description":"Unavailable spans in canonical coordinates (empty when all content is available).","items":{"$ref":"#/$defs/UnavailableRange"},"type":"array"}},"required":["source_sha256","extraction","passages"],"type":"object"},"Phone":{"additionalProperties":false,"description":"A telephone number the page shows.","properties":{"e164":{"arrived_in":"0.1","description":"The number in E.164, such as `+33123456789`, when it carries its\ncountry code or the document''s language tag carries a region, and\nit is a valid number there; `null` otherwise, as no country is\nguessed.","type":["string","null"]},"text":{"arrived_in":"0.1","description":"The text it was read from: its `tel:` link''s text, else the number\nas the text writes it.","type":"string"},"value":{"arrived_in":"0.1","description":"The number as written: its `tel:` link''s number, else the text''s.","type":"string"}},"required":["value","text","e164"],"type":"object"},"RangeUnit":{"description":"Passage citation offset unit.","oneOf":[{"const":"utf8_bytes","description":"Half-open UTF-8 byte offsets.","type":"string"}]},"ResolvedPassage":{"additionalProperties":false,"description":"A passage citation resolved against an authorized original document and\nmatching extraction.","properties":{"end":{"arrived_in":"0.1","description":"Exclusive end byte offset in UTF-8 bytes.","format":"uint64","minimum":0,"type":"integer"},"excerpt":{"arrived_in":"0.1","description":"Exact resolved excerpt at `[start, end)`.","type":"string"},"extraction":{"$ref":"#/$defs/ExtractionIdentity","arrived_in":"0.1","description":"Verified extraction rules and version."},"heading_path":{"arrived_in":"0.1","description":"Enclosing heading hierarchy from outermost to innermost.","items":{"type":"string"},"type":"array"},"page":{"arrived_in":"0.1","description":"1-based page number when present.","format":"uint32","minimum":0,"type":"integer"},"source_sha256":{"arrived_in":"0.1","description":"Verified observed source SHA-256 hex digest.","type":"string"},"start":{"arrived_in":"0.1","description":"Inclusive start byte offset in UTF-8 bytes.","format":"uint64","minimum":0,"type":"integer"},"unit":{"$ref":"#/$defs/RangeUnit","arrived_in":"0.1","description":"Explicit offset unit (`utf8_bytes`)."}},"required":["source_sha256","extraction","heading_path","unit","start","end","excerpt"],"type":"object"},"SocialNetwork":{"description":"A social network whose profiles the page links to.","oneOf":[{"const":"x","description":"X, formerly Twitter.","type":"string"},{"const":"linkedin","description":"`LinkedIn`.","type":"string"},{"const":"facebook","description":"Facebook.","type":"string"},{"const":"instagram","description":"Instagram.","type":"string"},{"const":"youtube","description":"`YouTube`.","type":"string"},{"const":"tiktok","description":"`TikTok`.","type":"string"},{"const":"github","description":"`GitHub`.","type":"string"},{"const":"mastodon","description":"A Mastodon instance''s profile, linked with `rel=\"me\"`.","type":"string"}]},"SocialProfile":{"additionalProperties":false,"description":"A social profile the page links to.","properties":{"network":{"$ref":"#/$defs/SocialNetwork","arrived_in":"0.1","description":"Its network."},"text":{"arrived_in":"0.1","description":"Its link''s text, white space collapsed.","type":"string"},"value":{"arrived_in":"0.1","description":"The profile''s URL, resolved against the document''s base URL.","type":"string"}},"required":["value","text","network"],"type":"object"},"Table":{"additionalProperties":false,"description":"A table of the page, in document order, a table inside another listed\non its own: each row its cells'' text, white space collapsed, a row''s\nheader kept as its first cell. Optional grid fields appear only when\n`tables.expand_grid` is enabled (`#4861`).","properties":{"body_rows":{"arrived_in":"0.1","description":"Its other rows, its `<tfoot>`''s last.","items":{"items":{"type":"string"},"type":"array"},"type":"array"},"caption":{"arrived_in":"0.1","description":"Its `<caption>`''s text; `null` when it has none.","type":["string","null"]},"grid":{"$ref":"#/$defs/TableGridOutcome","arrived_in":"0.1","description":"Expanded 2D grid or pre-allocation refusal when `expand_grid` is enabled."},"header_rows":{"arrived_in":"0.1","description":"Its header rows: its `<thead>`''s, else the rows it begins with whose\ncells are all `<th>`.","items":{"items":{"type":"string"},"type":"array"},"type":"array"},"parent_table_index":{"arrived_in":"0.1","description":"Enclosing table''s index when nested and `expand_grid` is enabled.","format":"uint32","minimum":0,"type":"integer"},"table_index":{"arrived_in":"0.1","description":"0-based document-order table index when `expand_grid` is enabled.","format":"uint32","minimum":0,"type":"integer"}},"required":["caption","header_rows","body_rows"],"type":"object"},"TableAnomaly":{"description":"Structural or malformed-input anomaly detected while building a [`TableGrid`].","oneOf":[{"description":"Two source cells cover the same `(row, col)` position.","properties":{"col":{"arrived_in":"0.1","description":"Grid column coordinate.","format":"uint32","minimum":0,"type":"integer"},"existing_cell":{"arrived_in":"0.1","description":"First source cell occupying the slot.","format":"uint32","minimum":0,"type":"integer"},"kind":{"const":"overlap","type":"string"},"overlapping_cell":{"arrived_in":"0.1","description":"Later source cell overlapping the slot.","format":"uint32","minimum":0,"type":"integer"},"row":{"arrived_in":"0.1","description":"Grid row coordinate.","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","row","col","existing_cell","overlapping_cell"],"type":"object"},{"description":"No source cell occupies `(row, col)` inside the grid rectangle.","properties":{"col":{"arrived_in":"0.1","description":"Grid column coordinate.","format":"uint32","minimum":0,"type":"integer"},"kind":{"const":"hole","type":"string"},"row":{"arrived_in":"0.1","description":"Grid row coordinate.","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","row","col"],"type":"object"},{"description":"A `colspan` or `rowspan` attribute had a malformed value and fell back to `fallback`.","properties":{"attribute":{"$ref":"#/$defs/TableSpanAttribute","arrived_in":"0.1","description":"Which attribute was malformed."},"cell_id":{"arrived_in":"0.1","description":"Source cell carrying the malformed attribute.","format":"uint32","minimum":0,"type":"integer"},"fallback":{"arrived_in":"0.1","description":"Fallback span used (`1`).","format":"uint32","minimum":0,"type":"integer"},"kind":{"const":"malformed_span","type":"string"},"raw_value":{"arrived_in":"0.1","description":"Raw attribute string.","type":"string"}},"required":["kind","cell_id","attribute","raw_value","fallback"],"type":"object"},{"description":"A `colspan` or `rowspan` attribute overflowed arithmetic bounds.","properties":{"attribute":{"$ref":"#/$defs/TableSpanAttribute","arrived_in":"0.1","description":"Which attribute overflowed."},"cell_id":{"arrived_in":"0.1","description":"Source cell carrying the overflowing attribute.","format":"uint32","minimum":0,"type":"integer"},"kind":{"const":"span_overflow","type":"string"},"raw_value":{"arrived_in":"0.1","description":"Raw attribute string.","type":"string"}},"required":["kind","cell_id","attribute","raw_value"],"type":"object"},{"description":"The expanded grid was explicitly truncated to fit bounds.","properties":{"kind":{"const":"truncated","type":"string"},"truncation":{"$ref":"#/$defs/TableTruncation","arrived_in":"0.1","description":"Truncation details."}},"required":["kind","truncation"],"type":"object"},{"description":"Header-reference resolution hit `max_header_refs` under `truncate` policy.","properties":{"kind":{"const":"header_refs_truncated","type":"string"},"limit":{"arrived_in":"0.1","description":"Configured `max_header_refs` limit.","format":"uint32","minimum":0,"type":"integer"},"observed":{"arrived_in":"0.1","description":"Total header-reference associations observed before capping, omitted on overflow.","format":"uint64","minimum":0,"type":"integer"}},"required":["kind","limit"],"type":"object"},{"description":"Recorded overlaps hit `max_overlaps` under `truncate` policy.","properties":{"kind":{"const":"overlaps_truncated","type":"string"},"limit":{"arrived_in":"0.1","description":"Configured `max_overlaps` limit.","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","limit"],"type":"object"}]},"TableCellKind":{"description":"Whether an original cell is a header (`<th>`) or data (`<td>`) cell.","oneOf":[{"const":"header","description":"`<th>`.","type":"string"},{"const":"data","description":"`<td>`.","type":"string"}]},"TableCellScope":{"description":"Explicit HTML `scope` attribute on a `<th>` cell.","oneOf":[{"const":"row","description":"`scope=\"row\"`.","type":"string"},{"const":"col","description":"`scope=\"col\"`.","type":"string"},{"const":"row_group","description":"`scope=\"rowgroup\"`.","type":"string"},{"const":"col_group","description":"`scope=\"colgroup\"`.","type":"string"}]},"TableGrid":{"description":"Expanded 2D grid linking every position to its original cell and ordered headers.","properties":{"anomalies":{"arrived_in":"0.1","description":"Explicit anomalies (overlaps, holes, malformed spans, overflow, truncation).","items":{"$ref":"#/$defs/TableAnomaly"},"type":"array"},"cells":{"arrived_in":"0.1","description":"All original cells in source order.","items":{"$ref":"#/$defs/TableSourceCell"},"type":"array"},"col_count":{"arrived_in":"0.1","description":"Number of columns in each row of `rows`.","format":"uint32","minimum":0,"type":"integer"},"row_count":{"arrived_in":"0.1","description":"Number of rows in `rows`.","format":"uint32","minimum":0,"type":"integer"},"rows":{"arrived_in":"0.1","description":"Rectangular `row_count x col_count` expanded grid.","items":{"items":{"$ref":"#/$defs/TableGridSlot"},"type":"array"},"type":"array"},"sections":{"arrived_in":"0.1","description":"Ordered sections (`head`, `body`, `foot`) and their grid row ranges.","items":{"$ref":"#/$defs/TableSection"},"type":"array"},"truncated":{"$ref":"#/$defs/TableTruncation","arrived_in":"0.1","description":"Truncation details when truncated under `overflow_policy: \"truncate\"`."}},"required":["row_count","col_count","sections","cells","rows"],"type":"object"},"TableGridOutcome":{"description":"Result of optional 2D grid expansion for one table.","oneOf":[{"description":"Grid expanded within configured bounds.","properties":{"grid":{"$ref":"#/$defs/TableGrid","arrived_in":"0.1","description":"Expanded 2D table grid."},"status":{"const":"expanded","type":"string"}},"required":["status","grid"],"type":"object"},{"description":"Grid refused before allocating the matrix.","properties":{"refusal":{"$ref":"#/$defs/TableGridRefusal","arrived_in":"0.1","description":"Pre-allocation refusal details."},"status":{"const":"refused","type":"string"}},"required":["status","refusal"],"type":"object"}]},"TableGridRefusal":{"description":"Why expanded grid generation was refused before allocation.","oneOf":[{"description":"Required dimensions or checked area exceeded bounds before allocation.","properties":{"kind":{"const":"excessive_area","type":"string"},"max_area":{"arrived_in":"0.1","description":"Configured `max_area`.","format":"uint32","minimum":0,"type":"integer"},"max_cols":{"arrived_in":"0.1","description":"Configured `max_cols`.","format":"uint32","minimum":0,"type":"integer"},"max_rows":{"arrived_in":"0.1","description":"Configured `max_rows`.","format":"uint32","minimum":0,"type":"integer"},"required_area":{"arrived_in":"0.1","description":"Checked product `required_rows * required_cols`, omitted on overflow.","format":"uint64","minimum":0,"type":"integer"},"required_cols":{"arrived_in":"0.1","description":"Required expanded column count.","format":"uint32","minimum":0,"type":"integer"},"required_rows":{"arrived_in":"0.1","description":"Required expanded row count.","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","required_rows","required_cols","max_rows","max_cols","max_area"],"type":"object"},{"description":"A cell''s span value overflowed integer arithmetic before allocation.","properties":{"attribute":{"$ref":"#/$defs/TableSpanAttribute","arrived_in":"0.1","description":"Which attribute overflowed."},"cell_id":{"arrived_in":"0.1","description":"Source cell carrying the overflowing attribute.","format":"uint32","minimum":0,"type":"integer"},"kind":{"const":"span_arithmetic_overflow","type":"string"},"raw_value":{"arrived_in":"0.1","description":"Raw attribute string.","type":"string"}},"required":["kind","cell_id","attribute","raw_value"],"type":"object"},{"description":"Required header-reference associations exceeded `max_header_refs` before allocation.","properties":{"kind":{"const":"excessive_header_refs","type":"string"},"max_header_refs":{"arrived_in":"0.1","description":"Configured `max_header_refs`.","format":"uint32","minimum":0,"type":"integer"},"required_header_refs":{"arrived_in":"0.1","description":"Total header-reference associations required, omitted on overflow.","format":"uint64","minimum":0,"type":"integer"}},"required":["kind","max_header_refs"],"type":"object"},{"description":"Malformed overlapping spans exceeded `max_overlaps`.","properties":{"kind":{"const":"excessive_overlaps","type":"string"},"max_overlaps":{"arrived_in":"0.1","description":"Configured `max_overlaps`.","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","max_overlaps"],"type":"object"}]},"TableGridSlot":{"description":"One position in an expanded 2D table grid: occupied by a source cell or an absent hole.","oneOf":[{"description":"Covered by one (or overlapping) source cell(s).","properties":{"cell_id":{"arrived_in":"0.1","description":"Identity of the original cell occupying this slot.","format":"uint32","minimum":0,"type":"integer"},"col_offset":{"arrived_in":"0.1","description":"Column offset from the cell''s origin (`0` at origin).","format":"uint32","minimum":0,"type":"integer"},"column_headers":{"arrived_in":"0.1","description":"Ordered parent-to-child column headers for this slot.","items":{"$ref":"#/$defs/TableHeaderRef"},"type":"array"},"explicit_headers":{"arrived_in":"0.1","description":"Ordered headers explicitly named via HTML `headers=\"...\"`.","items":{"$ref":"#/$defs/TableHeaderRef"},"type":"array"},"headers":{"arrived_in":"0.1","description":"Canonical ordered headers (`explicit_headers` when non-empty, else `column_headers` + deduplicated `row_headers`).","items":{"$ref":"#/$defs/TableHeaderRef"},"type":"array"},"is_origin":{"arrived_in":"0.1","description":"`true` only at the cell''s top-left origin position.","type":"boolean"},"kind":{"const":"occupied","type":"string"},"overlapping_cells":{"arrived_in":"0.1","description":"Additional original cell IDs that malformedly overlapped this slot.","items":{"format":"uint32","minimum":0,"type":"integer"},"type":"array"},"row_headers":{"arrived_in":"0.1","description":"Ordered left-to-right row headers for this slot.","items":{"$ref":"#/$defs/TableHeaderRef"},"type":"array"},"row_offset":{"arrived_in":"0.1","description":"Row offset from the cell''s origin (`0` at origin).","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","cell_id","is_origin","row_offset","col_offset"],"type":"object"},{"description":"Unoccupied gap in an irregular row or extended span.","properties":{"kind":{"const":"hole","type":"string"}},"required":["kind"],"type":"object"}]},"TableHeaderRef":{"description":"Reference to an original header cell associated with a grid slot.","properties":{"cell_id":{"arrived_in":"0.1","description":"Original header cell identity.","format":"uint32","minimum":0,"type":"integer"},"text":{"arrived_in":"0.1","description":"Collapsed text of the header cell.","type":"string"}},"required":["cell_id","text"],"type":"object"},"TableSection":{"description":"One row-group section in an expanded table grid.","properties":{"kind":{"$ref":"#/$defs/TableSectionKind","arrived_in":"0.1","description":"Section kind (`head`, `body`, `foot`)."},"row_count":{"arrived_in":"0.1","description":"Number of expanded grid rows in this section.","format":"uint32","minimum":0,"type":"integer"},"start_row":{"arrived_in":"0.1","description":"First expanded grid row index belonging to this section.","format":"uint32","minimum":0,"type":"integer"}},"required":["kind","start_row","row_count"],"type":"object"},"TableSectionKind":{"description":"Structural section of an HTML `<table>`.","oneOf":[{"const":"head","description":"`<thead>` or leading all-`<th>` rows.","type":"string"},{"const":"body","description":"`<tbody>` or direct `<tr>` rows.","type":"string"},{"const":"foot","description":"`<tfoot>` rows.","type":"string"}]},"TableSourceCell":{"description":"One original `<th>`/`<td>` cell in source order, preserving its identity\nacross every spanned grid position.","properties":{"colspan":{"arrived_in":"0.1","description":"Effective `colspan` (>= 1).","format":"uint32","minimum":0,"type":"integer"},"headers_attr":{"arrived_in":"0.1","description":"Whitespace-separated HTML `headers` attribute tokens.","items":{"type":"string"},"type":"array"},"html_id":{"arrived_in":"0.1","description":"Element `id` attribute when non-empty.","type":"string"},"id":{"arrived_in":"0.1","description":"0-based stable cell identity within this table.","format":"uint32","minimum":0,"type":"integer"},"kind":{"$ref":"#/$defs/TableCellKind","arrived_in":"0.1","description":"Header (`<th>`) or data (`<td>`)."},"nested_table_indices":{"arrived_in":"0.1","description":"Document-order indices of nested tables directly contained in this cell.","items":{"format":"uint32","minimum":0,"type":"integer"},"type":"array"},"origin":{"$ref":"#/$defs/GridPosition","arrived_in":"0.1","description":"Top-left anchor coordinate in the expanded grid, omitted if truncated before placement."},"rowspan":{"arrived_in":"0.1","description":"Effective `rowspan` (>= 1).","format":"uint32","minimum":0,"type":"integer"},"scope":{"$ref":"#/$defs/TableCellScope","arrived_in":"0.1","description":"Explicit HTML `scope` attribute when present and valid."},"section":{"$ref":"#/$defs/TableSectionKind","arrived_in":"0.1","description":"Section containing this cell."},"section_row_index":{"arrived_in":"0.1","description":"0-based row index within its section.","format":"uint32","minimum":0,"type":"integer"},"source_cell_index":{"arrived_in":"0.1","description":"0-based cell index within its `<tr>`.","format":"uint32","minimum":0,"type":"integer"},"source_row_index":{"arrived_in":"0.1","description":"0-based row index across the table''s ordered rows.","format":"uint32","minimum":0,"type":"integer"},"text":{"arrived_in":"0.1","description":"Collapsed cell text excluding nested tables.","type":"string"}},"required":["id","section","section_row_index","source_row_index","source_cell_index","kind","text","colspan","rowspan"],"type":"object"},"TableSpanAttribute":{"description":"Span attribute that carried a malformed or overflowing value.","oneOf":[{"const":"colspan","description":"`colspan`.","type":"string"},{"const":"rowspan","description":"`rowspan`.","type":"string"}]},"TableTruncation":{"description":"Details of explicit bounded truncation on an expanded table grid.","properties":{"kept_cols":{"arrived_in":"0.1","description":"Actual columns kept in the allocated grid.","format":"uint32","minimum":0,"type":"integer"},"kept_rows":{"arrived_in":"0.1","description":"Actual rows kept in the allocated grid.","format":"uint32","minimum":0,"type":"integer"},"max_area":{"arrived_in":"0.1","description":"Configured `max_area`.","format":"uint32","minimum":0,"type":"integer"},"max_cols":{"arrived_in":"0.1","description":"Configured `max_cols`.","format":"uint32","minimum":0,"type":"integer"},"max_rows":{"arrived_in":"0.1","description":"Configured `max_rows`.","format":"uint32","minimum":0,"type":"integer"},"observed_cols":{"arrived_in":"0.1","description":"Required columns observed before truncation.","format":"uint32","minimum":0,"type":"integer"},"observed_rows":{"arrived_in":"0.1","description":"Required rows observed before truncation.","format":"uint32","minimum":0,"type":"integer"},"reason":{"$ref":"#/$defs/TableTruncationReason","arrived_in":"0.1","description":"Primary bound that triggered truncation."}},"required":["reason","max_rows","max_cols","max_area","observed_rows","observed_cols","kept_rows","kept_cols"],"type":"object"},"TableTruncationReason":{"description":"Which bound triggered explicit truncation of an expanded table grid.","oneOf":[{"const":"max_rows","description":"Row count exceeded `max_rows`.","type":"string"},{"const":"max_cols","description":"Column count exceeded `max_cols`.","type":"string"},{"const":"max_area","description":"Checked area (`rows * cols`) exceeded `max_area`.","type":"string"}]},"TokenCount":{"additionalProperties":false,"description":"Token count labeled as exact or estimate (`#4866`).","properties":{"counter":{"arrived_in":"0.1","description":"Tokenizer or estimator name (`o200k_base` or `utf8_chars_div_4`).","type":"string"},"mode":{"$ref":"#/$defs/TokenCountMode","arrived_in":"0.1","description":"Whether the count is exact or a labeled estimate."},"tokens":{"arrived_in":"0.1","description":"Measured token count.","format":"uint64","minimum":0,"type":"integer"}},"required":["tokens","mode","counter"],"type":"object"},"TokenCountMode":{"description":"Token counting mode (`#4866`).","oneOf":[{"const":"exact","description":"Exact `o200k_base`.","type":"string"},{"const":"estimate","description":"Labeled estimate.","type":"string"}]},"UnavailableRange":{"additionalProperties":false,"description":"A range in canonical extraction coordinates that represents unavailable\ncontent (for example an unavailable page in a multi-page document).","properties":{"end":{"arrived_in":"0.1","description":"Exclusive end byte offset in UTF-8 bytes.","format":"uint64","minimum":0,"type":"integer"},"page":{"arrived_in":"0.1","description":"1-based page number when the unavailable span belongs to a page.","format":"uint32","minimum":0,"type":"integer"},"reason":{"arrived_in":"0.1","description":"Human-readable reason the span is unavailable.","type":"string"},"start":{"arrived_in":"0.1","description":"Inclusive start byte offset in UTF-8 bytes.","format":"uint64","minimum":0,"type":"integer"},"unit":{"$ref":"#/$defs/RangeUnit","arrived_in":"0.1","description":"Explicit offset unit (`utf8_bytes`)."}},"required":["start","end","unit","reason"],"type":"object"}},"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"description":"What `page.formats` answers: the formats the request asked for, and\nnone it did not, with the document''s URL, its base URL and, when a\nformat it asked for is read from the main content, whether the document\nhas main content. Text is as the document holds it, never repaired.","oneOf":[{"required":["main_content"]},{"required":["text_status"]}],"properties":{"base_url":{"arrived_in":"0.1","description":"The URL its relative URLs resolve against: its first `<base href>`,\nelse its URL.","type":"string"},"fetched_at":{"description":"When the engine read the page, in UTC (RFC 3339).","format":"date-time","type":"string"},"main_content":{"$ref":"#/$defs/MainContent","arrived_in":"0.1","description":"Whether it has main content, when the request asked for a format\nread from it ([`FormatsRequest::reads_main_content`])."},"markdown":{"arrived_in":"0.1","description":"Its content as Markdown, when the request asked for it.","type":"string"},"omissions":{"arrived_in":"0.1","description":"Omitted pages or positions with explicit reasons for non-HTML documents.","items":{"$ref":"#/$defs/DocumentOmission"},"type":"array"},"pages":{"arrived_in":"0.1","description":"Per-page outcomes in `1..=N` page order for paginated documents (PDF).","items":{"$ref":"#/$defs/DocumentPage"},"type":"array"},"status":{"description":"The status of the page''s response; null when the browser''s navigation answered none.","maximum":999,"minimum":100,"type":["integer","null"]},"text_status":{"$ref":"#/$defs/DocumentTextStatus","arrived_in":"0.1","description":"Selectable-text outcome for paginated/non-HTML documents (PDF)."},"url":{"arrived_in":"0.1","description":"The document''s URL, after redirects.","type":"string"}},"required":["url","base_url","markdown","status","fetched_at"],"title":"PageFormats","type":"object"}','20a78b2ae2e9274c1d490568aa9aecb93e3d005a9c0bb9eaaaf4aad3003190c7','["url"]');
CREATE TABLE declared_hooks (
            position INTEGER NOT NULL PRIMARY KEY,
            declaration TEXT NOT NULL
        ) STRICT;
CREATE TABLE domains (
            key TEXT NOT NULL PRIMARY KEY,
            ready_at INTEGER,
            backoffs INTEGER NOT NULL
        ) STRICT;
CREATE TABLE effect_journal (entry INTEGER PRIMARY KEY AUTOINCREMENT, namespace TEXT NOT NULL, request_url TEXT, request_label TEXT, key TEXT NOT NULL, repeatable INTEGER NOT NULL, state TEXT NOT NULL CHECK (state IN ('open', 'sent', 'done', 'uncertain', 'reconciled')), output TEXT, reason TEXT, first_command TEXT, since TEXT, performed_at TEXT, reconciled_by TEXT, reconciled_at TEXT, UNIQUE (namespace, key), CHECK ((namespace = '' AND request_url IS NULL AND request_label IS NULL) OR (namespace <> '' AND request_url IS NOT NULL AND request_label IS NOT NULL)), CHECK (state NOT IN ('sent', 'uncertain') OR since IS NOT NULL), CHECK (state <> 'done' OR performed_at IS NOT NULL), CHECK (state <> 'uncertain' OR reason IS NOT NULL), CHECK (state <> 'reconciled' OR (reconciled_by IS NOT NULL AND reconciled_at IS NOT NULL))) STRICT;
CREATE TABLE effect_secret (id INTEGER PRIMARY KEY CHECK (id = 1), secret BLOB NOT NULL) STRICT;
CREATE TABLE format (name TEXT NOT NULL PRIMARY KEY, version TEXT NOT NULL) STRICT;
INSERT INTO "format" VALUES('run-state','0.1');
CREATE TABLE host_lastmod_trust (
            host TEXT NOT NULL PRIMARY KEY,
            domain_key TEXT NOT NULL,
            trusted INTEGER NOT NULL DEFAULT 0,
            claims_judged INTEGER NOT NULL DEFAULT 0,
            confirmed INTEGER NOT NULL DEFAULT 0,
            false_claims INTEGER NOT NULL DEFAULT 0,
            misses INTEGER NOT NULL DEFAULT 0,
            news_false_claims INTEGER NOT NULL DEFAULT 0,
            window_outcomes TEXT NOT NULL DEFAULT ''
        ) STRICT, WITHOUT ROWID;
CREATE TABLE key_values (key TEXT NOT NULL PRIMARY KEY, value TEXT, content BLOB, content_type TEXT, file INTEGER, CHECK ((value IS NULL) <> (content_type IS NULL)), CHECK (content_type IS NULL OR ((content IS NULL) <> (file IS NULL)))) STRICT;
CREATE TABLE labels (
            name TEXT NOT NULL PRIMARY KEY,
            declaration TEXT NOT NULL
        ) STRICT;
INSERT INTO "labels" VALUES('page','{}');
CREATE TABLE learned_identities (
            identity TEXT NOT NULL PRIMARY KEY,
            rule INTEGER NOT NULL,
            crawl_request TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE learned_merge_counts (
            rule INTEGER NOT NULL PRIMARY KEY REFERENCES learned_rules (id),
            total INTEGER NOT NULL DEFAULT 0
        ) STRICT, WITHOUT ROWID;
CREATE TABLE learned_merges (
            rule INTEGER NOT NULL REFERENCES learned_rules (id),
            url TEXT NOT NULL,
            identity TEXT,
            UNIQUE (rule, url)
        ) STRICT;
CREATE TABLE learned_rules (
            id INTEGER NOT NULL PRIMARY KEY,
            kind TEXT NOT NULL,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            form TEXT NOT NULL,
            evidence TEXT NOT NULL,
            contradiction TEXT,
            UNIQUE (kind, host, path, parameter, form)
        ) STRICT;
CREATE TABLE notification_deliveries (
        event_id TEXT NOT NULL,
        channel TEXT NOT NULL,
        state TEXT NOT NULL,
        attempt INTEGER NOT NULL,
        run_epoch INTEGER NOT NULL,
        next_attempt_at INTEGER,
        failure TEXT,
        sink_owner BLOB,
        sink_notification_id INTEGER,
        CHECK ((sink_owner IS NULL) = (sink_notification_id IS NULL)),
        PRIMARY KEY (event_id, channel)
    ) STRICT;
CREATE TABLE open_lastmod_claims (
            work_item TEXT NOT NULL PRIMARY KEY,
            host TEXT NOT NULL,
            domain_key TEXT NOT NULL,
            kind TEXT NOT NULL,
            claimed_at_ms INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE outcomes (
            position INTEGER NOT NULL PRIMARY KEY,
            work_item TEXT NOT NULL,
            kind TEXT NOT NULL,
            label TEXT NOT NULL,
            attempts INTEGER NOT NULL,
            outcome TEXT NOT NULL
        ) STRICT;
CREATE TABLE page_sessions (position INTEGER NOT NULL PRIMARY KEY, is_default INTEGER NOT NULL, closed INTEGER NOT NULL, settings TEXT NOT NULL, identity_seed INTEGER NOT NULL, source BLOB, state BLOB) STRICT;
CREATE TABLE partition_domain_state (
            domain_key TEXT NOT NULL,
            area TEXT NOT NULL,
            state_json TEXT NOT NULL,
            PRIMARY KEY (domain_key, area)
        ) STRICT;
CREATE TABLE partitioned_crawl_membership (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            crawl_id TEXT NOT NULL,
            partition_index INTEGER NOT NULL,
            map_json TEXT NOT NULL
        ) STRICT;
CREATE TABLE payload_cap (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            max_size INTEGER NOT NULL
        ) STRICT;
INSERT INTO "payload_cap" VALUES(1,65536);
CREATE TABLE payload_labels (
            label TEXT NOT NULL PRIMARY KEY,
            schema TEXT,
            hash TEXT
        ) STRICT, WITHOUT ROWID;
INSERT INTO "payload_labels" VALUES('page',NULL,NULL);
CREATE TABLE payloads (
            request TEXT NOT NULL PRIMARY KEY,
            payload TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE plugin_change_acceptances (
        run_epoch INTEGER NOT NULL,
        plugin TEXT NOT NULL,
        previous_digest TEXT NOT NULL,
        new_digest TEXT,
        accepted_at TEXT NOT NULL,
        PRIMARY KEY (run_epoch, plugin)
    ) STRICT;
CREATE TABLE pool_blocked_address_blocks (
            domain_key TEXT NOT NULL,
            block TEXT NOT NULL,
            PRIMARY KEY (domain_key, block)
        ) STRICT;
CREATE TABLE pool_sessions (
            pool TEXT NOT NULL,
            position INTEGER NOT NULL,
            proxy_tier TEXT NOT NULL,
            sends_from TEXT NOT NULL,
            opened_at INTEGER NOT NULL,
            uses INTEGER NOT NULL,
            error_score REAL NOT NULL,
            retired_because TEXT,
            address_ordinal INTEGER,
            was_lent INTEGER NOT NULL,
            PRIMARY KEY (pool, position)
        ) STRICT;
CREATE TABLE pool_tiers (
            domain_key TEXT NOT NULL PRIMARY KEY,
            proxy_tier TEXT NOT NULL,
            browser INTEGER NOT NULL,
            state TEXT NOT NULL DEFAULT 'base'
        ) STRICT;
CREATE TABLE rate_limit_retries (
            work_item TEXT NOT NULL PRIMARY KEY,
            retried_from INTEGER NOT NULL,
            recovery_attempt INTEGER NOT NULL
        ) STRICT;
CREATE TABLE raw_cdp_attaches (
    attach_id TEXT NOT NULL PRIMARY KEY,
    page_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    work_item_id TEXT,
    opened_at TEXT NOT NULL,
    cut_reason TEXT,
    cut_at TEXT
) STRICT;
CREATE TABLE record_counts (
            dataset TEXT NOT NULL PRIMARY KEY,
            committed INTEGER NOT NULL,
            dropped INTEGER NOT NULL,
            rejected INTEGER NOT NULL
        ) STRICT;
CREATE TABLE record_drop_counts (
            dataset TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (dataset, reason)
        ) STRICT;
CREATE VIRTUAL TABLE record_search USING fts5(
            dataset UNINDEXED,
            number UNINDEXED,
            text,
            content = '',
            contentless_delete = 1,
            contentless_unindexed = 1,
            tokenize = 'unicode61 remove_diacritics 2 separators ''⁦⁧⁨⁩'''
        );
CREATE TABLE 'record_search_config'(k PRIMARY KEY, v) WITHOUT ROWID;
INSERT INTO "record_search_config" VALUES('version',4);
CREATE TABLE 'record_search_content'(id INTEGER PRIMARY KEY, c0, c1);
CREATE TABLE 'record_search_data'(id INTEGER PRIMARY KEY, block BLOB);
INSERT INTO "record_search_data" VALUES(1,X'');
INSERT INTO "record_search_data" VALUES(10,X'00000000FF000001000000');
CREATE TABLE 'record_search_docsize'(id INTEGER PRIMARY KEY, sz BLOB, origin INTEGER);
CREATE TABLE 'record_search_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;
CREATE TABLE recorded_responses ( position INTEGER PRIMARY KEY AUTOINCREMENT, recorded_at TEXT NOT NULL, method TEXT NOT NULL, url TEXT NOT NULL, request_headers TEXT NOT NULL, request_body BLOB NOT NULL, status INTEGER NOT NULL, response_headers TEXT NOT NULL, response_body BLOB NOT NULL, truncated INTEGER NOT NULL CHECK (truncated IN (0, 1)) ) STRICT;
CREATE TABLE records (
            dataset TEXT NOT NULL,
            number INTEGER NOT NULL,
            work_item TEXT NOT NULL,
            url TEXT NOT NULL,
            committed_at TEXT NOT NULL,
            data TEXT NOT NULL,
            schema_hash TEXT,
            provenance TEXT NOT NULL,
            PRIMARY KEY (dataset, number)
        ) STRICT;
CREATE TABLE rejected_records (
            dataset TEXT NOT NULL,
            number INTEGER NOT NULL,
            work_item TEXT NOT NULL,
            data TEXT NOT NULL,
            rejection TEXT NOT NULL,
            PRIMARY KEY (dataset, number)
        ) STRICT;
CREATE TABLE request_counts (
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (kind, name)
        ) STRICT;
CREATE TABLE revisits (
            work_item TEXT NOT NULL PRIMARY KEY,
            identity TEXT NOT NULL,
            domain_key TEXT NOT NULL,
            next_visit_at INTEGER,
            interval_ms INTEGER,
            last_fetched_at INTEGER,
            last_changed_at INTEGER,
            signature TEXT,
            etag TEXT,
            last_modified TEXT,
            visits INTEGER NOT NULL,
            changes INTEGER NOT NULL,
            consecutive_gone INTEGER NOT NULL DEFAULT 0,
            last_tier TEXT,
            at_min_floor INTEGER NOT NULL DEFAULT 0,
            floor_at_ms INTEGER
        ) STRICT;
CREATE TABLE robots_txt_copies (location TEXT NOT NULL PRIMARY KEY, status INTEGER, body BLOB, unreachable TEXT, CHECK ((status IS NULL) = (body IS NULL)), CHECK ((status IS NULL) <> (unreachable IS NULL))) STRICT;
CREATE TABLE rules_canonicals (
            host TEXT NOT NULL,
            form TEXT NOT NULL,
            url TEXT NOT NULL,
            canonical TEXT NOT NULL,
            PRIMARY KEY (host, form, url)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_cursors (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            value TEXT NOT NULL,
            page TEXT NOT NULL,
            url TEXT NOT NULL,
            second_value TEXT,
            second_page TEXT,
            second_url TEXT,
            refuted INTEGER NOT NULL,
            PRIMARY KEY (host, path, parameter)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_ended (
            crawl_request TEXT NOT NULL,
            rule INTEGER NOT NULL REFERENCES learned_rules (id),
            PRIMARY KEY (crawl_request, rule)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_offset_values (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            value INTEGER NOT NULL,
            url TEXT NOT NULL,
            PRIMARY KEY (host, path, parameter, value)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_offsets (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            anchor INTEGER NOT NULL,
            step INTEGER NOT NULL,
            low INTEGER NOT NULL,
            high INTEGER NOT NULL,
            count INTEGER NOT NULL,
            paged INTEGER NOT NULL,
            PRIMARY KEY (host, path, parameter)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_pages (
            crawl_request TEXT NOT NULL PRIMARY KEY,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            query TEXT NOT NULL,
            url TEXT NOT NULL,
            signature BLOB NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_pairs (
            host TEXT NOT NULL,
            parameter TEXT NOT NULL,
            form TEXT NOT NULL,
            one TEXT NOT NULL,
            other TEXT NOT NULL,
            matching INTEGER NOT NULL,
            UNIQUE (host, parameter, form, one, other)
        ) STRICT;
CREATE TABLE rules_patterns (
            host TEXT NOT NULL,
            pattern TEXT NOT NULL,
            streak INTEGER NOT NULL,
            first TEXT,
            PRIMARY KEY (host, pattern)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_residues (
            crawl_request TEXT NOT NULL,
            parameter TEXT NOT NULL,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            residue TEXT NOT NULL,
            url TEXT NOT NULL,
            signature BLOB NOT NULL,
            PRIMARY KEY (crawl_request, parameter)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE rules_signatures (
            host TEXT NOT NULL,
            signature BLOB NOT NULL,
            PRIMARY KEY (host, signature)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE run (
        run_id TEXT NOT NULL PRIMARY KEY,
        kind TEXT NOT NULL,
        needs TEXT NOT NULL,
        caller TEXT NOT NULL,
        epoch INTEGER NOT NULL,
        inputs TEXT NOT NULL,
        lifecycle TEXT NOT NULL,
        stop_reason TEXT,
        verdict TEXT,
        completeness TEXT,
        started_at TEXT NOT NULL,
        ended_at TEXT,
        policy_version TEXT,
        weakened TEXT NOT NULL DEFAULT '[]',
        journal_position INTEGER NOT NULL DEFAULT 0,
        binding TEXT,
        clean_up_digest TEXT,
        clean_up_published_at TEXT,
        fixed_settings TEXT NOT NULL DEFAULT '{}',
        setting_digests TEXT NOT NULL DEFAULT '{}',
        uncapped INTEGER NOT NULL DEFAULT 0,
        progress_message TEXT,
        nothing_done TEXT,
        redone TEXT,
        report TEXT,
        charges TEXT NOT NULL DEFAULT 'synced' CHECK (charges IN ('synced', 'deferred', 'unsynced')),
        instance_id BLOB,
        live_epoch INTEGER NOT NULL DEFAULT 1
    ) STRICT;
INSERT INTO "run" VALUES('code-free','crawl','foxhound','os_user',1,'{"seeds":[{"label":"page","url":"https://shop.test/more/more/more/"}]}','finished',NULL,'verified','unverified','2026-01-05T09:00:51.361Z','2026-01-05T09:00:51.361Z','sha256:0227dc879fda140d','[]',2,NULL,'sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca','2026-10-22T23:42:37Z','{"crawl.continuous.enabled":false,"crawl.keep_url_fragment":false,"crawl.scope.exclude":[],"crawl.scope.include":[],"crawl.scope.strategy":"same_hostname","crawl.yield.eligibility":"committed","crawl.yield.min_documents":null,"crawl.yield.normalize_url":"canonical","crawl.yield.output":"records","plugins":{},"warc.compression":"gzip","warc.enabled":false,"warc.folder":null}','{"fetch.tier":"a321f717224d7f734e098a468af88534a4b8e212f49fd254a9a8475dc3b248f3","network.resolve":"06f5be6d842aa7e34b596c0656c8cde06f867f0c378f182baf86022b7c584946"}',0,NULL,NULL,NULL,'{"run_id":"code-free","lifecycle":"finished","verdict":"verified","completeness":"unverified","completeness_reasons":[{"code":"crawl.max_segment_repeats","message":"`crawl.max_segment_repeats` refused 1 URL the crawl would otherwise have admitted.","count":1}],"started_at":"2026-01-05T09:00:51.361Z","ended_at":"2026-01-05T09:00:51.361Z","usage":{"model":{"calls":0,"tokens":0,"input_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0,"reasoning_tokens":0,"price":null},"browser_time":0,"proxy_bytes":0,"requests":0,"limits":[{"scope":{"kind":"install","id":""},"usage_kind":"requests","amount":1000,"left":983,"set_by":"client"}]},"policy_version":"sha256:0227dc879fda140d","clean_up_rules":{"version":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","published_at":"2026-10-22T23:42:37Z"},"nothing_done":{"reason":"no_seed_handled","seeds":[{"reason":"max_segment_repeats","count":1}]},"learned_rules":[],"records":[],"requests":{"blocked":0,"failed":0,"pending":0,"skipped":0,"succeeded":0}}','unsynced',X'655BAD642506CFCBBAE87B9AACA54E49',1);
CREATE TABLE run_file_chunks (sha256 TEXT NOT NULL, offset INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY (sha256, offset)) STRICT;
CREATE TABLE run_files (position INTEGER NOT NULL PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, sha256 TEXT NOT NULL, size INTEGER NOT NULL) STRICT;
CREATE TABLE run_key (
    id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    wrapped BLOB NOT NULL,
    key_reference TEXT NOT NULL
) STRICT;
CREATE TABLE run_plugins (
        name TEXT NOT NULL PRIMARY KEY,
        form TEXT NOT NULL DEFAULT 'process',
        kind TEXT,
        origin TEXT,
        digest TEXT,
        network_level TEXT NOT NULL,
        confinement TEXT NOT NULL DEFAULT 'full',
        confinement_missing TEXT NOT NULL DEFAULT '[]'
    ) STRICT;
CREATE TABLE scope (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            strategy TEXT NOT NULL,
            include TEXT NOT NULL,
            exclude TEXT NOT NULL
        ) STRICT;
INSERT INTO "scope" VALUES(1,'same_hostname','[]','[]');
CREATE TABLE scope_seeds (
            host TEXT NOT NULL,
            port INTEGER NOT NULL,
            scheme TEXT NOT NULL,
            domain TEXT NOT NULL,
            PRIMARY KEY (host, port, scheme)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE seeds (
            position INTEGER NOT NULL PRIMARY KEY,
            answer TEXT NOT NULL
        ) STRICT;
INSERT INTO "seeds" VALUES(1,'{"kind":"not_added","reason":"max_segment_repeats","url":"https://shop.test/more/more/more/"}');
CREATE TABLE sink_acknowledgements (
            dataset TEXT NOT NULL,
            sink TEXT NOT NULL,
            acknowledged_number INTEGER NOT NULL,
            PRIMARY KEY (dataset, sink)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE sink_dead_letters (
            sink TEXT NOT NULL,
            delivery_id TEXT NOT NULL,
            run_id TEXT NOT NULL,
            run_epoch INTEGER NOT NULL,
            dataset TEXT NOT NULL,
            record_number INTEGER NOT NULL,
            committed_at TEXT NOT NULL,
            record TEXT NOT NULL,
            reason TEXT NOT NULL,
            attempts INTEGER NOT NULL,
            PRIMARY KEY (sink, delivery_id)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE sink_notifications (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sink TEXT NOT NULL,
            event TEXT NOT NULL,
            reason TEXT NOT NULL,
            occurred_at TEXT NOT NULL
        ) STRICT;
CREATE TABLE sink_state (
            sink TEXT NOT NULL PRIMARY KEY,
            guarantee_class TEXT NOT NULL,
            status TEXT NOT NULL,
            paused_reason TEXT,
            outside_dedup_window INTEGER NOT NULL,
            undeclared_datasets TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE sitemap_entries (
            work_item TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (work_item, reason)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE sitemap_failures (
            url TEXT NOT NULL PRIMARY KEY,
            seed TEXT NOT NULL,
            code TEXT NOT NULL,
            status INTEGER,
            message TEXT NOT NULL
        ) STRICT;
CREATE TABLE sitemaps (
            work_item TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL UNIQUE,
            seed TEXT NOT NULL,
            rules TEXT NOT NULL,
            read INTEGER NOT NULL,
            nesting INTEGER NOT NULL,
            is_news INTEGER NOT NULL DEFAULT 0
        ) STRICT;
CREATE TABLE syndication_entries (
            work_item TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (work_item, reason)
        ) STRICT, WITHOUT ROWID;
CREATE TABLE syndication_failures (
            work_item TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL,
            code TEXT NOT NULL,
            status INTEGER,
            message TEXT NOT NULL
        ) STRICT;
CREATE TABLE syndication_sources (
            work_item TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL UNIQUE,
            rules TEXT NOT NULL,
            reads INTEGER NOT NULL,
            failures INTEGER NOT NULL,
            ttl_ms INTEGER,
            update_period_ms INTEGER,
            policy_interval_ms INTEGER,
            hub_url TEXT
        ) STRICT;
CREATE TABLE tags (position INTEGER NOT NULL PRIMARY KEY, tag TEXT NOT NULL) STRICT;
CREATE TABLE tier_choices (
            label TEXT NOT NULL,
            domain_key TEXT NOT NULL,
            unit TEXT NOT NULL,
            PRIMARY KEY (label, domain_key)
        ) STRICT;
CREATE TABLE trace_gaps (
            gap_id INTEGER PRIMARY KEY AUTOINCREMENT,
            from_seq INTEGER NOT NULL,
            to_seq INTEGER NOT NULL,
            reason TEXT NOT NULL,
            dropped_entries INTEGER,
            evicted_bytes INTEGER,
            recorded_at TEXT
        ) STRICT;
CREATE TABLE trace_mask_map (
            path TEXT NOT NULL PRIMARY KEY,
            masking_status TEXT NOT NULL,
            sha256 TEXT NOT NULL,
            bytes INTEGER NOT NULL,
            scope TEXT NOT NULL
        ) STRICT;
INSERT INTO "trace_mask_map" VALUES('provenance.jsonl','capture_masked','e0f721a78bb160f55633a12875512441a415c4de6b11b855ea473a79a5446cdb',266,'kept_output');
CREATE TABLE trace_meta (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            trace_keep TEXT NOT NULL,
            no_trace_mark TEXT,
            no_trace_reason TEXT,
            no_trace_folder TEXT,
            no_trace_stopped_at TEXT,
            had_takeover INTEGER NOT NULL DEFAULT 0,
            had_effect INTEGER NOT NULL DEFAULT 0,
            retained INTEGER NOT NULL DEFAULT 1,
            redaction_enabled INTEGER NOT NULL DEFAULT 1,
            mask_map_digest TEXT
        ) STRICT;
INSERT INTO "trace_meta" VALUES(1,'when_needed','no_trace','not_needed',NULL,NULL,0,0,0,1,'9049087d0eda4eebd77ea5d80d8b0f3574658e4de746e230660d320299837007');
CREATE TABLE trace_segments (
            segment_id INTEGER NOT NULL PRIMARY KEY,
            filename TEXT NOT NULL,
            first_seq INTEGER NOT NULL,
            last_seq INTEGER NOT NULL,
            entry_count INTEGER NOT NULL,
            bytes INTEGER NOT NULL,
            closed INTEGER NOT NULL,
            has_frames INTEGER NOT NULL DEFAULT 0
        ) STRICT;
CREATE TABLE trap_link_suspected (
            work_item TEXT NOT NULL PRIMARY KEY,
            revealable INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE unclean (id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1)) STRICT;
CREATE TABLE url_fragments (
            scope TEXT NOT NULL PRIMARY KEY,
            keeps INTEGER NOT NULL
        ) STRICT;
INSERT INTO "url_fragments" VALUES('run',0);
CREATE TABLE usage (
        slice_id INTEGER NOT NULL,
        epoch INTEGER NOT NULL,
        used INTEGER NOT NULL,
        PRIMARY KEY (slice_id, epoch)
    ) STRICT;
CREATE TABLE usage_parts (
        usage_kind TEXT NOT NULL,
        part TEXT NOT NULL,
        amount INTEGER NOT NULL,
        PRIMARY KEY (usage_kind, part)
    ) STRICT;
CREATE TABLE usage_totals (
        usage_kind TEXT NOT NULL,
        currency TEXT NOT NULL,
        amount INTEGER NOT NULL,
        PRIMARY KEY (usage_kind, currency)
    ) STRICT;
CREATE TABLE useful_documents (
            identity TEXT NOT NULL PRIMARY KEY,
            recorded_at INTEGER NOT NULL,
            domain_key TEXT NOT NULL DEFAULT ''
        ) STRICT;
CREATE TABLE visited (
            identity TEXT NOT NULL PRIMARY KEY,
            crawl_request TEXT NOT NULL,
            last_seen_at INTEGER
        ) STRICT, WITHOUT ROWID;
CREATE TABLE warc_files ( sequence INTEGER NOT NULL PRIMARY KEY, filename TEXT NOT NULL, committed_length INTEGER NOT NULL ) STRICT;
CREATE TABLE warnings (
        position INTEGER NOT NULL PRIMARY KEY,
        code TEXT NOT NULL,
        message TEXT NOT NULL,
        sessions TEXT NOT NULL,
        folder TEXT,
        path TEXT,
        details TEXT
    ) STRICT;
CREATE TABLE work_item_positions (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            reserved INTEGER NOT NULL
        ) STRICT;
CREATE TABLE work_items (
            id TEXT NOT NULL PRIMARY KEY,
            position INTEGER NOT NULL UNIQUE,
            url TEXT NOT NULL,
            method TEXT NOT NULL,
            headers TEXT,
            secret_headers TEXT,
            body BLOB,
            label TEXT NOT NULL,
            depth INTEGER NOT NULL,
            status TEXT NOT NULL,
            attempts INTEGER NOT NULL,
            retried_from INTEGER NOT NULL,
            lease_epoch INTEGER NOT NULL,
            error_code TEXT,
            domain_key TEXT,
            priority INTEGER NOT NULL,
            forefront INTEGER,
            initial_interval_ms INTEGER
        ) STRICT;
CREATE TABLE yield_endings (
            position INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
            ended_at INTEGER NOT NULL,
            lifecycle TEXT NOT NULL,
            verdict TEXT NOT NULL,
            yield_json TEXT NOT NULL
        ) STRICT;
CREATE INDEX idx_batch_deliveries_position
            ON batch_deliveries (position, delivery_seq DESC);
CREATE INDEX idx_batch_positions_crawl_request
            ON batch_positions (crawl_request_id)
            WHERE crawl_request_id IS NOT NULL;
CREATE INDEX idx_batch_positions_duplicate_of
            ON batch_positions (duplicate_of_request_id)
            WHERE duplicate_of_request_id IS NOT NULL;
CREATE INDEX outcomes_by_work_item ON outcomes (work_item, position);
CREATE INDEX pending_sink_notifications
         ON notification_deliveries (state, attempt, sink_notification_id)
         WHERE sink_notification_id IS NOT NULL AND (state = 'waiting' OR state = 'sending');
CREATE INDEX pool_sessions_open ON pool_sessions (pool, position)
            WHERE retired_because IS NULL;
CREATE INDEX revisits_by_identity
            ON revisits (identity);
CREATE INDEX revisits_due
            ON revisits (domain_key, next_visit_at, work_item)
            WHERE next_visit_at IS NOT NULL;
CREATE INDEX revisits_next_due
            ON revisits (next_visit_at, domain_key, work_item)
            WHERE next_visit_at IS NOT NULL;
CREATE INDEX rules_ended_by_rule ON rules_ended (rule);
CREATE INDEX rules_pages_by_query ON rules_pages (host, path, query);
CREATE INDEX rules_pages_by_url ON rules_pages (url);
CREATE INDEX rules_residues_by_residue
            ON rules_residues (host, path, residue, parameter);
CREATE INDEX scope_seeds_by_domain ON scope_seeds (domain);
CREATE INDEX useful_documents_domain_key
            ON useful_documents (domain_key);
CREATE INDEX visited_by_last_seen
            ON visited (last_seen_at) WHERE last_seen_at IS NOT NULL;
CREATE INDEX work_items_by_domain
            ON work_items (status, domain_key, forefront DESC, priority DESC, position);
CREATE INDEX work_items_by_status ON work_items (status, position);
CREATE INDEX work_items_unkeyed ON work_items (position)
            WHERE domain_key IS NULL;
COMMIT;
