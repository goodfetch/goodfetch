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
INSERT INTO "attempt_errors" VALUES('3',1,'secret_unbound','no scope binds the Secret placeholder `api_token`; bind it in `secrets.placeholders` of the connection, the Run or the Session (bound: )','{"bound":[],"placeholder":"api_token"}');
INSERT INTO "attempt_errors" VALUES('5',1,'deadline_exceeded','no first byte','{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}');
INSERT INTO "attempt_errors" VALUES('2',1,'deadline_exceeded','no first byte','{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}');
INSERT INTO "attempt_errors" VALUES('11',1,'deadline_exceeded','no first byte','{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}');
INSERT INTO "attempt_errors" VALUES('12',1,'deadline_exceeded','no first byte','{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}');
INSERT INTO "attempt_errors" VALUES('13',1,'deadline_exceeded','no first byte','{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}');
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
INSERT INTO "bounds" VALUES(1,3,100,2083,20,2,5,1);
CREATE TABLE bounds_admitted (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            count INTEGER NOT NULL
        ) STRICT;
INSERT INTO "bounds_admitted" VALUES(1,21);
CREATE TABLE bounds_path_budgets (
            position INTEGER NOT NULL PRIMARY KEY,
            pattern TEXT NOT NULL,
            max_requests INTEGER NOT NULL
        ) STRICT;
INSERT INTO "bounds_path_budgets" VALUES(0,'/pages/*',1);
CREATE TABLE bounds_path_counts (
            pattern TEXT NOT NULL PRIMARY KEY,
            admitted INTEGER NOT NULL,
            refused INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "bounds_path_counts" VALUES('/pages/*',1,1);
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
CREATE TABLE dataset_sequences (
            dataset TEXT NOT NULL PRIMARY KEY,
            last_record_number INTEGER NOT NULL DEFAULT 0,
            last_rejected_number INTEGER NOT NULL DEFAULT 0
        ) STRICT, WITHOUT ROWID;
INSERT INTO "dataset_sequences" VALUES('links',3,0);
INSERT INTO "dataset_sequences" VALUES('pages',3,1);
CREATE TABLE datasets (
            name TEXT NOT NULL PRIMARY KEY,
            position INTEGER NOT NULL,
            schema TEXT,
            schema_hash TEXT,
            key TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "datasets" VALUES('links',1,NULL,NULL,'[]');
INSERT INTO "datasets" VALUES('pages',0,'{"properties":{"title":{"type":"string"},"url":{"type":"string"}},"required":["url"],"type":"object"}','0cc5066123c66c6b05b623ef251d6f0ecc72c6335a787255f2d42c7dfb19f1a4','["url"]');
CREATE TABLE declared_hooks (
            position INTEGER NOT NULL PRIMARY KEY,
            declaration TEXT NOT NULL
        ) STRICT;
INSERT INTO "declared_hooks" VALUES(0,'{"name":"audit","stage":"page_ready","labels":["archived"]}');
CREATE TABLE domains (
            key TEXT NOT NULL PRIMARY KEY,
            ready_at INTEGER,
            backoffs INTEGER NOT NULL
        ) STRICT;
INSERT INTO "domains" VALUES('list.test',1767603650361,0);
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
INSERT INTO "labels" VALUES('archived','{}');
INSERT INTO "labels" VALUES('guarded','{}');
INSERT INTO "labels" VALUES('home','{"payload":{"type":["object","null"]}}');
INSERT INTO "labels" VALUES('listed','{}');
INSERT INTO "labels" VALUES('product','{}');
CREATE TABLE learned_identities (
            identity TEXT NOT NULL PRIMARY KEY,
            rule INTEGER NOT NULL,
            crawl_request TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "learned_identities" VALUES('GET https://list.test/items?n=1',1,'6');
INSERT INTO "learned_identities" VALUES('GET https://list.test/items?n=2',1,'8');
INSERT INTO "learned_identities" VALUES('GET https://list.test/items?n=3',1,'10');
CREATE TABLE learned_merge_counts (
            rule INTEGER NOT NULL PRIMARY KEY REFERENCES learned_rules (id),
            total INTEGER NOT NULL DEFAULT 0
        ) STRICT, WITHOUT ROWID;
INSERT INTO "learned_merge_counts" VALUES(1,7);
INSERT INTO "learned_merge_counts" VALUES(2,2);
CREATE TABLE learned_merges (
            rule INTEGER NOT NULL REFERENCES learned_rules (id),
            url TEXT NOT NULL,
            identity TEXT,
            UNIQUE (rule, url)
        ) STRICT;
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=1&ref=a',NULL);
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=2',NULL);
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=2&ref=b',NULL);
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=3&ref=c',NULL);
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=3&ref=d',NULL);
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=3',NULL);
INSERT INTO "learned_merges" VALUES(2,'https://list.test/guide',NULL);
INSERT INTO "learned_merges" VALUES(2,'https://list.test/guide/',NULL);
INSERT INTO "learned_merges" VALUES(1,'https://list.test/items?n=1&ref=z','GET https://list.test/items?n=1&ref=z');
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
INSERT INTO "learned_rules" VALUES(1,'no_effect_parameter','list.test','','ref','','3 pairs of URLs differing only by `ref` served pages of matching signatures, and no pair pages of differing ones: https://list.test/items?n=1 and https://list.test/items?n=1&ref=a; https://list.test/items?n=2 and https://list.test/items?n=2&ref=b; https://list.test/items?n=3 and https://list.test/items?n=3&ref=c.',NULL);
INSERT INTO "learned_rules" VALUES(2,'equivalent_form','list.test','','','trailing_slash','https://list.test/guide redirected to https://list.test/guide/, which differs from it only by a trailing slash.','https://list.test/guide and https://list.test/guide/, both fetched and neither redirected, served pages of differing signatures.');
INSERT INTO "learned_rules" VALUES(3,'cursor_pagination','list.test','/rows','offset','','`offset` steps by 20 on https://list.test/rows (https://list.test/rows?offset=0, https://list.test/rows?offset=20, https://list.test/rows?offset=40), and three of its pages each link one value of `after` of their own: https://list.test/rows?offset=0 links https://list.test/rows?after=r20/sale, https://list.test/rows?offset=20 links https://list.test/rows?after=r40/sale, and https://list.test/rows?offset=40 links https://list.test/rows?after=r60/sale.',NULL);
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
INSERT INTO "notification_deliveries" VALUES('sink_crawl_warehouse_1_sink_paused','ops-webhook','waiting',0,1,0,NULL,X'42424242424242424242424242424242',1);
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
INSERT INTO "outcomes" VALUES(1,'3','failed','home',1,'{"position":1,"request":{"id":"3","url":"https://api.test/search","label":"home","depth":0},"attempts":1,"errors":[{"attempt":1,"code":"secret_unbound","message":"no scope binds the Secret placeholder `api_token`; bind it in `secrets.placeholders` of the connection, the Run or the Session (bound: )","details":{"bound":[],"placeholder":"api_token"}}],"ended_at":"2026-01-05T09:00:02Z","kind":"failed","error":{"attempt":1,"code":"secret_unbound","message":"no scope binds the Secret placeholder `api_token`; bind it in `secrets.placeholders` of the connection, the Run or the Session (bound: )","details":{"bound":[],"placeholder":"api_token"}}}');
INSERT INTO "outcomes" VALUES(2,'4','blocked','guarded',1,'{"position":2,"request":{"id":"4","url":"https://guarded.test/","label":"guarded","depth":0},"attempts":1,"errors":[],"ended_at":"2026-01-05T09:00:03Z","kind":"blocked","cause":"challenge"}');
INSERT INTO "outcomes" VALUES(3,'5','failed','listed',1,'{"position":3,"request":{"id":"5","url":"https://list.test/items?n=1","label":"listed","depth":0},"attempts":1,"errors":[{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}],"ended_at":"2026-01-05T09:00:03Z","kind":"failed","error":{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}}');
INSERT INTO "outcomes" VALUES(4,'1','succeeded','home',1,'{"position":4,"request":{"id":"1","url":"https://shop.test/","label":"home","depth":0},"attempts":1,"errors":[],"ended_at":"2026-01-05T09:00:03Z","kind":"succeeded","records":[{"dataset":"pages","committed":1,"dropped":0,"rejected":1},{"dataset":"links","committed":1,"dropped":0,"rejected":0}]}');
INSERT INTO "outcomes" VALUES(5,'2','failed','product',1,'{"position":5,"request":{"id":"2","url":"https://shop.test/broken","label":"product","depth":0},"attempts":1,"errors":[{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}],"ended_at":"2026-01-05T09:00:04Z","kind":"failed","error":{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}}');
INSERT INTO "outcomes" VALUES(6,'25','succeeded','home',1,'{"position":6,"request":{"id":"25","url":"https://outlet.test/sale","label":"home","depth":1},"attempts":1,"errors":[],"ended_at":"2026-01-05T09:00:06Z","kind":"succeeded","records":[{"dataset":"pages","committed":1,"dropped":0,"rejected":0},{"dataset":"links","committed":1,"dropped":0,"rejected":0}]}');
INSERT INTO "outcomes" VALUES(7,'14','succeeded','home',1,'{"position":7,"request":{"id":"14","url":"https://shop.test/pages/1","label":"home","depth":0},"attempts":1,"errors":[],"ended_at":"2026-01-05T09:00:08.77Z","kind":"succeeded","records":[{"dataset":"pages","committed":1,"dropped":0,"rejected":0},{"dataset":"links","committed":1,"dropped":0,"rejected":0}]}');
INSERT INTO "outcomes" VALUES(8,'11','failed','listed',1,'{"position":8,"request":{"id":"11","url":"https://list.test/rows?offset=0","label":"listed","depth":0},"attempts":1,"errors":[{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}],"ended_at":"2026-01-05T09:00:15.974Z","kind":"failed","error":{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}}');
INSERT INTO "outcomes" VALUES(9,'12','failed','listed',1,'{"position":9,"request":{"id":"12","url":"https://list.test/rows?offset=20","label":"listed","depth":0},"attempts":1,"errors":[{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}],"ended_at":"2026-01-05T09:00:21.504Z","kind":"failed","error":{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}}');
INSERT INTO "outcomes" VALUES(10,'13','failed','listed',1,'{"position":10,"request":{"id":"13","url":"https://list.test/rows?offset=40","label":"listed","depth":0},"attempts":1,"errors":[{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}],"ended_at":"2026-01-05T09:00:29.881Z","kind":"failed","error":{"attempt":1,"code":"deadline_exceeded","message":"no first byte","details":{"elapsed":30000,"limit":{"key":"timeout.first_byte","layer":"default","value":30000},"waited_for":"first_byte"}}}');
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
INSERT INTO "payload_labels" VALUES('archived',NULL,NULL);
INSERT INTO "payload_labels" VALUES('guarded',NULL,NULL);
INSERT INTO "payload_labels" VALUES('home','{"type":["object","null"]}','5d4827562aefcfb1c3413607ff8ccbcce66217250c6ee5c6565bd52ef9eebc64');
INSERT INTO "payload_labels" VALUES('listed',NULL,NULL);
INSERT INTO "payload_labels" VALUES('product',NULL,NULL);
CREATE TABLE payloads (
            request TEXT NOT NULL PRIMARY KEY,
            payload TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "payloads" VALUES('1','{"depth":0}');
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
INSERT INTO "pool_blocked_address_blocks" VALUES('guarded.test','ipv4/24:8323072');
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
INSERT INTO "pool_sessions" VALUES('',1,'none','transport',1767603600000,3,0.0,NULL,0,0);
INSERT INTO "pool_sessions" VALUES('',2,'none','transport',1767603600000,2,0.0,NULL,1,0);
INSERT INTO "pool_sessions" VALUES('',3,'none','transport',1767603600000,1,1.0,'blocked',2,0);
INSERT INTO "pool_sessions" VALUES('',4,'none','transport',1767603600000,5,0.0,NULL,3,0);
CREATE TABLE pool_tiers (
            domain_key TEXT NOT NULL PRIMARY KEY,
            proxy_tier TEXT NOT NULL,
            browser INTEGER NOT NULL,
            state TEXT NOT NULL DEFAULT 'base'
        ) STRICT;
INSERT INTO "pool_tiers" VALUES('guarded.test','none',1,'base');
CREATE TABLE rate_limit_retries (
            work_item TEXT NOT NULL PRIMARY KEY,
            retried_from INTEGER NOT NULL,
            recovery_attempt INTEGER NOT NULL
        ) STRICT;
INSERT INTO "rate_limit_retries" VALUES('21',0,2);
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
INSERT INTO "record_counts" VALUES('pages',3,0,1);
INSERT INTO "record_counts" VALUES('links',3,0,0);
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
INSERT INTO "record_search" VALUES('pages',1,NULL);
INSERT INTO "record_search" VALUES('links',1,NULL);
INSERT INTO "record_search" VALUES('pages',2,NULL);
INSERT INTO "record_search" VALUES('links',2,NULL);
INSERT INTO "record_search" VALUES('pages',3,NULL);
INSERT INTO "record_search" VALUES('links',3,NULL);
CREATE TABLE 'record_search_config'(k PRIMARY KEY, v) WITHOUT ROWID;
INSERT INTO "record_search_config" VALUES('version',4);
CREATE TABLE 'record_search_content'(id INTEGER PRIMARY KEY, c0, c1);
INSERT INTO "record_search_content" VALUES(1,'pages',1);
INSERT INTO "record_search_content" VALUES(2,'links',1);
INSERT INTO "record_search_content" VALUES(3,'pages',2);
INSERT INTO "record_search_content" VALUES(4,'links',2);
INSERT INTO "record_search_content" VALUES(5,'pages',3);
INSERT INTO "record_search_content" VALUES(6,'links',3);
CREATE TABLE 'record_search_data'(id INTEGER PRIMARY KEY, block BLOB);
INSERT INTO "record_search_data" VALUES(1,X'06000018');
INSERT INTO "record_search_data" VALUES(10,X'00000000FF0000010106060006010101010100000102010102020000010301010303000001040101040400000105010105050000010601010606000001');
INSERT INTO "record_search_data" VALUES(137438953473,X'00000027063068747470730106010203010473686F700108010202040104746573740106010205040C0C');
INSERT INTO "record_search_data" VALUES(274877906945,X'00000033073062726F6B656E0206010205010568747470730206010202010473686F7002060102030104746573740206010204040D0C0B');
INSERT INTO "record_search_data" VALUES(412316860417,X'00000027063068747470730306010203010473686F700308010202040104746573740306010205040C0C');
INSERT INTO "record_search_data" VALUES(549755813889,X'00000033073062726F6B656E0406010205010568747470730406010202010473686F7004060102030104746573740406010204040D0C0B');
INSERT INTO "record_search_data" VALUES(687194767361,X'00000027063068747470730506010203010473686F700508010202040104746573740506010205040C0C');
INSERT INTO "record_search_data" VALUES(824633720833,X'00000033073062726F6B656E0606010205010568747470730606010202010473686F7006060102030104746573740606010204040D0C0B');
CREATE TABLE 'record_search_docsize'(id INTEGER PRIMARY KEY, sz BLOB, origin INTEGER);
INSERT INTO "record_search_docsize" VALUES(1,X'000004',1);
INSERT INTO "record_search_docsize" VALUES(2,X'000004',2);
INSERT INTO "record_search_docsize" VALUES(3,X'000004',3);
INSERT INTO "record_search_docsize" VALUES(4,X'000004',4);
INSERT INTO "record_search_docsize" VALUES(5,X'000004',5);
INSERT INTO "record_search_docsize" VALUES(6,X'000004',6);
CREATE TABLE 'record_search_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;
INSERT INTO "record_search_idx" VALUES(1,X'',2);
INSERT INTO "record_search_idx" VALUES(2,X'',2);
INSERT INTO "record_search_idx" VALUES(3,X'',2);
INSERT INTO "record_search_idx" VALUES(4,X'',2);
INSERT INTO "record_search_idx" VALUES(5,X'',2);
INSERT INTO "record_search_idx" VALUES(6,X'',2);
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
INSERT INTO "records" VALUES('pages',1,'1','https://shop.test/','2026-01-05T09:00:03Z','{"title":"Shop","url":"https://shop.test/"}','0cc5066123c66c6b05b623ef251d6f0ecc72c6335a787255f2d42c7dfb19f1a4','{"clean_up_rules":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","encoding":{"encoding":"UTF-8","source":"header"},"request_id":"1","tier":{"chosen":"forced","forced_by":"run","tier":"http"},"value_transforms":[]}');
INSERT INTO "records" VALUES('links',1,'1','https://shop.test/','2026-01-05T09:00:03Z','{"href":"https://shop.test/broken"}',NULL,'{"clean_up_rules":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","encoding":{"encoding":"UTF-8","source":"header"},"request_id":"1","tier":{"chosen":"forced","forced_by":"run","tier":"http"},"value_transforms":[]}');
INSERT INTO "records" VALUES('pages',2,'25','https://outlet.test/sale','2026-01-05T09:00:06Z','{"title":"Shop","url":"https://shop.test/"}','0cc5066123c66c6b05b623ef251d6f0ecc72c6335a787255f2d42c7dfb19f1a4','{"clean_up_rules":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","encoding":{"encoding":"UTF-8","source":"header"},"request_id":"25","tier":{"chosen":"forced","forced_by":"run","tier":"http"},"value_transforms":[]}');
INSERT INTO "records" VALUES('links',2,'25','https://outlet.test/sale','2026-01-05T09:00:06Z','{"href":"https://shop.test/broken"}',NULL,'{"clean_up_rules":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","encoding":{"encoding":"UTF-8","source":"header"},"request_id":"25","tier":{"chosen":"forced","forced_by":"run","tier":"http"},"value_transforms":[]}');
INSERT INTO "records" VALUES('pages',3,'14','https://shop.test/pages/1','2026-01-05T09:00:08.77Z','{"title":"Shop","url":"https://shop.test/"}','0cc5066123c66c6b05b623ef251d6f0ecc72c6335a787255f2d42c7dfb19f1a4','{"clean_up_rules":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","encoding":{"encoding":"UTF-8","source":"header"},"request_id":"14","tier":{"chosen":"forced","forced_by":"run","tier":"http"},"value_transforms":[]}');
INSERT INTO "records" VALUES('links',3,'14','https://shop.test/pages/1','2026-01-05T09:00:08.77Z','{"href":"https://shop.test/broken"}',NULL,'{"clean_up_rules":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","encoding":{"encoding":"UTF-8","source":"header"},"request_id":"14","tier":{"chosen":"forced","forced_by":"run","tier":"http"},"value_transforms":[]}');
CREATE TABLE rejected_records (
            dataset TEXT NOT NULL,
            number INTEGER NOT NULL,
            work_item TEXT NOT NULL,
            data TEXT NOT NULL,
            rejection TEXT NOT NULL,
            PRIMARY KEY (dataset, number)
        ) STRICT;
INSERT INTO "rejected_records" VALUES('pages',1,'1','{"title":"No address"}','{"issues":[{"message":"\"url\" is a required property","path":""}],"reason":"A Record of the Dataset `pages` does not hold, so it was not staged: \"url\" is a required property"}');
CREATE TABLE request_counts (
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (kind, name)
        ) STRICT;
INSERT INTO "request_counts" VALUES('failed','secret_unbound',1);
INSERT INTO "request_counts" VALUES('blocked','challenge',1);
INSERT INTO "request_counts" VALUES('failed','deadline_exceeded',5);
INSERT INTO "request_counts" VALUES('succeeded','',3);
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
INSERT INTO "rules_canonicals" VALUES('list.test','scheme','https://list.test/items?n=1','http://list.test/items?n=1');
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
INSERT INTO "rules_cursors" VALUES('list.test','/rows','after','r20/sale','https://list.test/rows?offset=0','https://list.test/rows?after=r20/sale','r40/sale','https://list.test/rows?offset=20','https://list.test/rows?after=r40/sale',0);
CREATE TABLE rules_ended (
            crawl_request TEXT NOT NULL,
            rule INTEGER NOT NULL REFERENCES learned_rules (id),
            PRIMARY KEY (crawl_request, rule)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "rules_ended" VALUES('10',1);
INSERT INTO "rules_ended" VALUES('15',2);
INSERT INTO "rules_ended" VALUES('16',2);
INSERT INTO "rules_ended" VALUES('17',1);
INSERT INTO "rules_ended" VALUES('6',1);
INSERT INTO "rules_ended" VALUES('7',1);
INSERT INTO "rules_ended" VALUES('8',1);
INSERT INTO "rules_ended" VALUES('9',1);
CREATE TABLE rules_offset_values (
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            parameter TEXT NOT NULL,
            value INTEGER NOT NULL,
            url TEXT NOT NULL,
            PRIMARY KEY (host, path, parameter, value)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "rules_offset_values" VALUES('list.test','/items','n',1,'https://list.test/items?n=1');
INSERT INTO "rules_offset_values" VALUES('list.test','/items','n',2,'https://list.test/items?n=2');
INSERT INTO "rules_offset_values" VALUES('list.test','/rows','offset',0,'https://list.test/rows?offset=0');
INSERT INTO "rules_offset_values" VALUES('list.test','/rows','offset',20,'https://list.test/rows?offset=20');
INSERT INTO "rules_offset_values" VALUES('list.test','/rows','offset',40,'https://list.test/rows?offset=40');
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
INSERT INTO "rules_offsets" VALUES('list.test','/items','n',1,1,1,2,2,0);
INSERT INTO "rules_offsets" VALUES('list.test','/rows','offset',0,20,0,40,3,1);
CREATE TABLE rules_pages (
            crawl_request TEXT NOT NULL PRIMARY KEY,
            host TEXT NOT NULL,
            path TEXT NOT NULL,
            query TEXT NOT NULL,
            url TEXT NOT NULL,
            signature BLOB NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "rules_pages" VALUES('1','shop.test','/','','https://shop.test/',X'E5ADAA0D5A50ACDD9DB6B0DFE44539278670AAF516E549CB75C7D7205EF87EC8');
INSERT INTO "rules_pages" VALUES('10','list.test','/items','n=3&ref=c','https://list.test/items?n=3&ref=c',X'3333333333333333333333333333333333333333333333333333333333333333');
INSERT INTO "rules_pages" VALUES('11','list.test','/rows','offset=0','https://list.test/rows?offset=0',X'BD5CC37D2B90B36FDBB5AC71E8B9B54089950B1F205EC4B7E39C7FC2124ABA39');
INSERT INTO "rules_pages" VALUES('12','list.test','/rows','offset=20','https://list.test/rows?offset=20',X'DA9F555019388929252426958FB762AD8F362704D5B726EAA8A8C71633CBD287');
INSERT INTO "rules_pages" VALUES('13','list.test','/rows','offset=40','https://list.test/rows?offset=40',X'C0824ED446F6456FF101EF50F00BE6A7D66B65D00E521AD697138B090D0FBB6F');
INSERT INTO "rules_pages" VALUES('14','shop.test','/pages/1','','https://shop.test/pages/1',X'02EC18F1FB312DAD2BFDECB2306A105221BCD8686CD656D6F4D18BD81C07D991');
INSERT INTO "rules_pages" VALUES('15','list.test','/guide','','https://list.test/guide',X'6767676767676767676767676767676767676767676767676767676767676767');
INSERT INTO "rules_pages" VALUES('16','list.test','/guide/','','https://list.test/guide/',X'6868686868686868686868686868686868686868686868686868686868686868');
INSERT INTO "rules_pages" VALUES('2','shop.test','/broken','','https://shop.test/broken',X'4BFF38ABCDC6277E34168C3B3C0C5DD0B2B4E82EB9449D0DB143004BFCBAAAFD');
INSERT INTO "rules_pages" VALUES('25','outlet.test','/sale','','https://outlet.test/sale',X'12AFC63172B9490AD94BAD409108B6621E3F366FAC138B4617C6A18139BD5D0F');
INSERT INTO "rules_pages" VALUES('4','guarded.test','/','','https://guarded.test/',X'0DB7F1157A3804BAAABB5F555AD30FF56B33C2863FE35359A8A869DA600F938F');
INSERT INTO "rules_pages" VALUES('5','list.test','/items','n=1','https://list.test/items?n=1',X'3131313131313131313131313131313131313131313131313131313131313131');
INSERT INTO "rules_pages" VALUES('6','list.test','/items','n=1&ref=a','https://list.test/items?n=1&ref=a',X'3131313131313131313131313131313131313131313131313131313131313131');
INSERT INTO "rules_pages" VALUES('7','list.test','/items','n=2','https://list.test/items?n=2',X'3232323232323232323232323232323232323232323232323232323232323232');
INSERT INTO "rules_pages" VALUES('8','list.test','/items','n=2&ref=b','https://list.test/items?n=2&ref=b',X'3232323232323232323232323232323232323232323232323232323232323232');
INSERT INTO "rules_pages" VALUES('9','list.test','/items','n=3','https://list.test/items?n=3',X'3333333333333333333333333333333333333333333333333333333333333333');
CREATE TABLE rules_pairs (
            host TEXT NOT NULL,
            parameter TEXT NOT NULL,
            form TEXT NOT NULL,
            one TEXT NOT NULL,
            other TEXT NOT NULL,
            matching INTEGER NOT NULL,
            UNIQUE (host, parameter, form, one, other)
        ) STRICT;
INSERT INTO "rules_pairs" VALUES('list.test','ref','','https://list.test/items?n=1','https://list.test/items?n=1&ref=a',1);
INSERT INTO "rules_pairs" VALUES('list.test','n','','https://list.test/items?n=1','https://list.test/items?n=2',0);
INSERT INTO "rules_pairs" VALUES('list.test','ref','','https://list.test/items?n=2','https://list.test/items?n=2&ref=b',1);
INSERT INTO "rules_pairs" VALUES('list.test','ref','','https://list.test/items?n=3','https://list.test/items?n=3&ref=c',1);
INSERT INTO "rules_pairs" VALUES('list.test','','trailing_slash','https://list.test/guide','https://list.test/guide/',0);
INSERT INTO "rules_pairs" VALUES('list.test','offset','','https://list.test/rows?offset=0','https://list.test/rows?offset=20',0);
CREATE TABLE rules_patterns (
            host TEXT NOT NULL,
            pattern TEXT NOT NULL,
            streak INTEGER NOT NULL,
            first TEXT,
            PRIMARY KEY (host, pattern)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "rules_patterns" VALUES('guarded.test','/',0,NULL);
INSERT INTO "rules_patterns" VALUES('list.test','/guide',0,NULL);
INSERT INTO "rules_patterns" VALUES('list.test','/guide/',0,NULL);
INSERT INTO "rules_patterns" VALUES('list.test','/items',1,'https://list.test/items?n=3&ref=c');
INSERT INTO "rules_patterns" VALUES('list.test','/rows',0,NULL);
INSERT INTO "rules_patterns" VALUES('outlet.test','/sale',0,NULL);
INSERT INTO "rules_patterns" VALUES('shop.test','/',0,NULL);
INSERT INTO "rules_patterns" VALUES('shop.test','/broken',0,NULL);
INSERT INTO "rules_patterns" VALUES('shop.test','/pages/{number}',0,NULL);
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
INSERT INTO "rules_residues" VALUES('10','ref','list.test','/items','n=3','https://list.test/items?n=3&ref=c',X'3333333333333333333333333333333333333333333333333333333333333333');
INSERT INTO "rules_residues" VALUES('11','offset','list.test','/rows','','https://list.test/rows?offset=0',X'BD5CC37D2B90B36FDBB5AC71E8B9B54089950B1F205EC4B7E39C7FC2124ABA39');
INSERT INTO "rules_residues" VALUES('12','offset','list.test','/rows','','https://list.test/rows?offset=20',X'DA9F555019388929252426958FB762AD8F362704D5B726EAA8A8C71633CBD287');
INSERT INTO "rules_residues" VALUES('5','n','list.test','/items','','https://list.test/items?n=1',X'3131313131313131313131313131313131313131313131313131313131313131');
INSERT INTO "rules_residues" VALUES('6','n','list.test','/items','ref=a','https://list.test/items?n=1&ref=a',X'3131313131313131313131313131313131313131313131313131313131313131');
INSERT INTO "rules_residues" VALUES('6','ref','list.test','/items','n=1','https://list.test/items?n=1&ref=a',X'3131313131313131313131313131313131313131313131313131313131313131');
INSERT INTO "rules_residues" VALUES('7','n','list.test','/items','','https://list.test/items?n=2',X'3232323232323232323232323232323232323232323232323232323232323232');
INSERT INTO "rules_residues" VALUES('8','ref','list.test','/items','n=2','https://list.test/items?n=2&ref=b',X'3232323232323232323232323232323232323232323232323232323232323232');
CREATE TABLE rules_signatures (
            host TEXT NOT NULL,
            signature BLOB NOT NULL,
            PRIMARY KEY (host, signature)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "rules_signatures" VALUES('guarded.test',X'0DB7F1157A3804BAAABB5F555AD30FF56B33C2863FE35359A8A869DA600F938F');
INSERT INTO "rules_signatures" VALUES('list.test',X'3131313131313131313131313131313131313131313131313131313131313131');
INSERT INTO "rules_signatures" VALUES('list.test',X'3232323232323232323232323232323232323232323232323232323232323232');
INSERT INTO "rules_signatures" VALUES('list.test',X'3333333333333333333333333333333333333333333333333333333333333333');
INSERT INTO "rules_signatures" VALUES('list.test',X'6767676767676767676767676767676767676767676767676767676767676767');
INSERT INTO "rules_signatures" VALUES('list.test',X'6868686868686868686868686868686868686868686868686868686868686868');
INSERT INTO "rules_signatures" VALUES('list.test',X'BD5CC37D2B90B36FDBB5AC71E8B9B54089950B1F205EC4B7E39C7FC2124ABA39');
INSERT INTO "rules_signatures" VALUES('list.test',X'C0824ED446F6456FF101EF50F00BE6A7D66B65D00E521AD697138B090D0FBB6F');
INSERT INTO "rules_signatures" VALUES('list.test',X'DA9F555019388929252426958FB762AD8F362704D5B726EAA8A8C71633CBD287');
INSERT INTO "rules_signatures" VALUES('outlet.test',X'12AFC63172B9490AD94BAD409108B6621E3F366FAC138B4617C6A18139BD5D0F');
INSERT INTO "rules_signatures" VALUES('shop.test',X'02EC18F1FB312DAD2BFDECB2306A105221BCD8686CD656D6F4D18BD81C07D991');
INSERT INTO "rules_signatures" VALUES('shop.test',X'4BFF38ABCDC6277E34168C3B3C0C5DD0B2B4E82EB9449D0DB143004BFCBAAAFD');
INSERT INTO "rules_signatures" VALUES('shop.test',X'E5ADAA0D5A50ACDD9DB6B0DFE44539278670AAF516E549CB75C7D7205EF87EC8');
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
INSERT INTO "run" VALUES('crawl','crawl','foxhound','os_user',1,'{"seeds":[{"label":"home","payload":{"depth":0},"url":"https://shop.test/"},{"label":"product","url":"https://shop.test/broken"},{"label":"home","url":"https://SHOP.test:443/"},{"body":"eyJwYWdlIjoxfQ==","headers":{"X-Compat":"1"},"key":"search-1","label":"home","method":"POST","secret_headers":{"Authorization":{"form":"value","placeholder":"api_token","prefix":"Bearer "}},"url":"https://api.test/search"},{"label":"guarded","url":"https://guarded.test/"},{"label":"home","url":"https://shop.test/more/more/more/"},{"label":"listed","url":"https://list.test/items?n=1"},{"label":"listed","url":"https://list.test/items?n=1&ref=a"},{"label":"listed","url":"https://list.test/items?n=2"},{"label":"listed","url":"https://list.test/items?n=2&ref=b"},{"label":"listed","url":"https://list.test/items?n=3"},{"label":"listed","url":"https://list.test/items?n=3&ref=c"},{"label":"listed","url":"https://list.test/rows?offset=0"},{"label":"listed","url":"https://list.test/rows?offset=20"},{"label":"listed","url":"https://list.test/rows?offset=40"},{"label":"home","url":"https://shop.test/pages/1"},{"label":"home","url":"https://shop.test/pages/2"},{"label":"listed","url":"https://list.test/guide"},{"label":"listed","url":"https://list.test/guide/"}]}','finished',NULL,'verified','incomplete','2026-01-05T09:00:00Z','2026-01-05T09:00:51.361Z','sha256:0227dc879fda140d','[]',21,NULL,'sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca','2026-10-22T23:42:37Z','{"crawl.continuous.enabled":false,"crawl.keep_url_fragment":false,"crawl.scope.exclude":["**/admin/**"],"crawl.scope.include":["**/sale"],"crawl.scope.strategy":"all","crawl.yield.eligibility":"committed","crawl.yield.min_documents":1,"crawl.yield.normalize_url":"canonical","crawl.yield.output":"records","plugins":{},"warc.compression":"gzip","warc.enabled":false,"warc.folder":null}','{"crawl.max_depth":"4e07408562bedb8b60ce05c1decfe3ad16b72230967de01f640b7e4729b49fce","crawl.max_requests":"ad57366865126e55649ecb23ae1d48887544976efea46a48eb5d85a6eeb4d306","crawl.path_budgets":"90dd86e243149e6b5a6fb9acc3ba81ec5ba400e7ac6a3efb33c8059375a41be7","egress.local_addresses":"b309a0134773b80571c2f1bc7e563fdcbd3786fa27e00f66ee7aff1ccd6a8a9e","fetch.tier":"a321f717224d7f734e098a468af88534a4b8e212f49fd254a9a8475dc3b248f3","network.resolve":"06f5be6d842aa7e34b596c0656c8cde06f867f0c378f182baf86022b7c584946"}',0,NULL,NULL,NULL,'{"run_id":"crawl","lifecycle":"finished","verdict":"verified","completeness":"incomplete","completeness_reasons":[{"code":"crawl.max_segment_repeats","message":"`crawl.max_segment_repeats` refused 1 URL the crawl would otherwise have admitted.","count":1},{"code":"crawl.path_budgets","message":"`crawl.path_budgets`''s entry `/pages/*` refused 1 URL past its 1 request the crawl would otherwise have admitted.","count":1},{"code":"failed_requests","message":"6 requests in the crawl''s scope ended `failed` (`deadline_exceeded`: 5, `secret_unbound`: 1), so the pages only they link were never reached; `failedRequests()` lists them and `retryFailed()` re-admits them.","count":6},{"code":"learned_rule_stopped","message":"A contradicting pair stopped the learned rule about a trailing slash on list.test, which had merged 2 URLs the crawl did not get back.","count":2},{"code":"source_failed","message":"2 admitted discovery sources definitively failed to fetch or parse, so URLs only they listed may be missing.","count":2}],"started_at":"2026-01-05T09:00:00Z","ended_at":"2026-01-05T09:00:51.361Z","usage":{"model":{"calls":0,"tokens":0,"input_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0,"reasoning_tokens":0,"price":null},"browser_time":0,"proxy_bytes":0,"requests":17,"limits":[{"scope":{"kind":"install","id":""},"usage_kind":"requests","amount":1000,"left":983,"set_by":"client"}]},"policy_version":"sha256:0227dc879fda140d","clean_up_rules":{"version":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","published_at":"2026-10-22T23:42:37Z"},"learned_rules":[{"evidence":"3 pairs of URLs differing only by `ref` served pages of matching signatures, and no pair pages of differing ones: https://list.test/items?n=1 and https://list.test/items?n=1&ref=a; https://list.test/items?n=2 and https://list.test/items?n=2&ref=b; https://list.test/items?n=3 and https://list.test/items?n=3&ref=c.","host":"list.test","kind":"no_effect_parameter","merged":["https://list.test/items?n=1&ref=a","https://list.test/items?n=2","https://list.test/items?n=2&ref=b","https://list.test/items?n=3&ref=c","https://list.test/items?n=3&ref=d","https://list.test/items?n=3","https://list.test/items?n=1&ref=z"],"parameter":"ref"},{"contradiction":"https://list.test/guide and https://list.test/guide/, both fetched and neither redirected, served pages of differing signatures.","evidence":"https://list.test/guide redirected to https://list.test/guide/, which differs from it only by a trailing slash.","form":"trailing_slash","host":"list.test","kind":"equivalent_form","merged":["https://list.test/guide","https://list.test/guide/"]},{"evidence":"`offset` steps by 20 on https://list.test/rows (https://list.test/rows?offset=0, https://list.test/rows?offset=20, https://list.test/rows?offset=40), and three of its pages each link one value of `after` of their own: https://list.test/rows?offset=0 links https://list.test/rows?after=r20/sale, https://list.test/rows?offset=20 links https://list.test/rows?after=r40/sale, and https://list.test/rows?offset=40 links https://list.test/rows?after=r60/sale.","host":"list.test","kind":"cursor_pagination","merged":[],"parameter":"offset","path":"/rows"}],"records":[{"committed":3,"dataset":"links","dropped":0,"rejected":0},{"committed":3,"dataset":"pages","dropped":0,"rejected":1}],"requests":{"blocked":1,"by_block_cause":[{"count":1,"name":"challenge"}],"by_error_code":[{"count":5,"name":"deadline_exceeded"},{"count":1,"name":"secret_unbound"}],"failed":6,"pending":0,"skipped":0,"succeeded":3},"sinks":[{"dead_letters":1,"guarantee_class":"fenced","name":"warehouse","outside_dedup_window":0,"status":"complete_with_rejections"}],"sitemaps":[{"added":0,"failed":0,"failures":[],"not_added":2,"not_added_by_reason":[{"count":1,"name":"no_rule"},{"count":1,"name":"out_of_scope"}],"read":1,"seed":"https://maps.test/sitemap.xml"},{"added":0,"failed":1,"failures":[{"code":"response_not_ok","message":"The sitemap https://maps.test/missing.xml answered 404, not a sitemap.","status":404,"url":"https://maps.test/missing.xml"}],"not_added":0,"not_added_by_reason":[],"read":0,"seed":"https://maps.test/missing.xml"}],"sources":[{"added":0,"failed":0,"not_added":1,"not_added_by_reason":[{"count":1,"name":"no_rule"}],"read":1,"url":"https://feeds.test/atom.xml"},{"added":0,"failed":1,"failure":{"code":"response_not_ok","message":"The syndication feed https://feeds.test/missing.xml answered 404.","status":404,"url":"https://feeds.test/missing.xml"},"not_added":0,"not_added_by_reason":[],"read":0,"url":"https://feeds.test/missing.xml"}],"yield_report":{"comparison":{"baseline_eligible":false,"completeness":"incomplete","eligible_for_deletion_comparison":false,"lifecycle":"finished","minimum":1,"qualified":3,"verdict":"verified","withheld_reasons":["completeness_incomplete"],"yield_status":"passed"},"eligibility":"committed","minimum":1,"normalize_url":"canonical","output":"records","pre_yield_verdict":"verified","qualified":3,"status":"passed"}}','unsynced',X'77DB7B33A6A55DCBB74C73EF91CE21EE',1);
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
INSERT INTO "scope" VALUES(1,'all','["**/sale"]','["**/admin/**"]');
CREATE TABLE scope_seeds (
            host TEXT NOT NULL,
            port INTEGER NOT NULL,
            scheme TEXT NOT NULL,
            domain TEXT NOT NULL,
            PRIMARY KEY (host, port, scheme)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "scope_seeds" VALUES('api.test',0,'https','api.test');
INSERT INTO "scope_seeds" VALUES('feeds.test',0,'https','feeds.test');
INSERT INTO "scope_seeds" VALUES('guarded.test',0,'https','guarded.test');
INSERT INTO "scope_seeds" VALUES('list.test',0,'https','list.test');
INSERT INTO "scope_seeds" VALUES('maps.test',0,'https','maps.test');
INSERT INTO "scope_seeds" VALUES('shop.test',0,'https','shop.test');
CREATE TABLE seeds (
            position INTEGER NOT NULL PRIMARY KEY,
            answer TEXT NOT NULL
        ) STRICT;
INSERT INTO "seeds" VALUES(1,'{"kind":"added","id":"1","url":"https://shop.test/"}');
INSERT INTO "seeds" VALUES(2,'{"kind":"added","id":"2","url":"https://shop.test/broken"}');
INSERT INTO "seeds" VALUES(3,'{"kind":"not_added","reason":"duplicate","url":"https://SHOP.test:443/"}');
INSERT INTO "seeds" VALUES(4,'{"kind":"added","id":"3","url":"https://api.test/search"}');
INSERT INTO "seeds" VALUES(5,'{"kind":"added","id":"4","url":"https://guarded.test/"}');
INSERT INTO "seeds" VALUES(6,'{"kind":"not_added","reason":"max_segment_repeats","url":"https://shop.test/more/more/more/"}');
INSERT INTO "seeds" VALUES(7,'{"kind":"added","id":"5","url":"https://list.test/items?n=1"}');
INSERT INTO "seeds" VALUES(8,'{"kind":"added","id":"6","url":"https://list.test/items?n=1&ref=a"}');
INSERT INTO "seeds" VALUES(9,'{"kind":"added","id":"7","url":"https://list.test/items?n=2"}');
INSERT INTO "seeds" VALUES(10,'{"kind":"added","id":"8","url":"https://list.test/items?n=2&ref=b"}');
INSERT INTO "seeds" VALUES(11,'{"kind":"added","id":"9","url":"https://list.test/items?n=3"}');
INSERT INTO "seeds" VALUES(12,'{"kind":"added","id":"10","url":"https://list.test/items?n=3&ref=c"}');
INSERT INTO "seeds" VALUES(13,'{"kind":"added","id":"11","url":"https://list.test/rows?offset=0"}');
INSERT INTO "seeds" VALUES(14,'{"kind":"added","id":"12","url":"https://list.test/rows?offset=20"}');
INSERT INTO "seeds" VALUES(15,'{"kind":"added","id":"13","url":"https://list.test/rows?offset=40"}');
INSERT INTO "seeds" VALUES(16,'{"kind":"added","id":"14","url":"https://shop.test/pages/1"}');
INSERT INTO "seeds" VALUES(17,'{"kind":"not_added","reason":"path_budget","url":"https://shop.test/pages/2"}');
INSERT INTO "seeds" VALUES(18,'{"kind":"added","id":"15","url":"https://list.test/guide"}');
INSERT INTO "seeds" VALUES(19,'{"kind":"added","id":"16","url":"https://list.test/guide/"}');
CREATE TABLE sink_acknowledgements (
            dataset TEXT NOT NULL,
            sink TEXT NOT NULL,
            acknowledged_number INTEGER NOT NULL,
            PRIMARY KEY (dataset, sink)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "sink_acknowledgements" VALUES('books','warehouse',1);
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
INSERT INTO "sink_dead_letters" VALUES('warehouse','crawl/warehouse/links/1','crawl',1,'links',1,'2026-01-05T09:00:01Z','{"href":"https://shop.test/broken"}','check constraint failed',1);
CREATE TABLE sink_notifications (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sink TEXT NOT NULL,
            event TEXT NOT NULL,
            reason TEXT NOT NULL,
            occurred_at TEXT NOT NULL
        ) STRICT;
INSERT INTO "sink_notifications" VALUES(1,'warehouse','sink_paused','three days failing','2026-01-05T09:00:01Z');
CREATE TABLE sink_state (
            sink TEXT NOT NULL PRIMARY KEY,
            guarantee_class TEXT NOT NULL,
            status TEXT NOT NULL,
            paused_reason TEXT,
            outside_dedup_window INTEGER NOT NULL,
            undeclared_datasets TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
INSERT INTO "sink_state" VALUES('warehouse','fenced','complete_with_rejections','three_days_failing',0,'[]');
CREATE TABLE sitemap_entries (
            work_item TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (work_item, reason)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "sitemap_entries" VALUES('21','no_rule',1);
INSERT INTO "sitemap_entries" VALUES('21','out_of_scope',1);
CREATE TABLE sitemap_failures (
            url TEXT NOT NULL PRIMARY KEY,
            seed TEXT NOT NULL,
            code TEXT NOT NULL,
            status INTEGER,
            message TEXT NOT NULL
        ) STRICT;
INSERT INTO "sitemap_failures" VALUES('https://maps.test/missing.xml','22','response_not_ok',404,'The sitemap https://maps.test/missing.xml answered 404, not a sitemap.');
CREATE TABLE sitemaps (
            work_item TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL UNIQUE,
            seed TEXT NOT NULL,
            rules TEXT NOT NULL,
            read INTEGER NOT NULL,
            nesting INTEGER NOT NULL,
            is_news INTEGER NOT NULL DEFAULT 0
        ) STRICT;
INSERT INTO "sitemaps" VALUES('21','https://maps.test/sitemap.xml','21','[{"pattern":"**/books/*","label":"home"}]',1,0,1);
INSERT INTO "sitemaps" VALUES('22','https://maps.test/missing.xml','22','[{"pattern":"**/books/*","label":"home"}]',0,0,0);
CREATE TABLE syndication_entries (
            work_item TEXT NOT NULL,
            reason TEXT NOT NULL,
            count INTEGER NOT NULL,
            PRIMARY KEY (work_item, reason)
        ) STRICT, WITHOUT ROWID;
INSERT INTO "syndication_entries" VALUES('23','no_rule',1);
CREATE TABLE syndication_failures (
            work_item TEXT NOT NULL PRIMARY KEY,
            url TEXT NOT NULL,
            code TEXT NOT NULL,
            status INTEGER,
            message TEXT NOT NULL
        ) STRICT;
INSERT INTO "syndication_failures" VALUES('24','https://feeds.test/missing.xml','response_not_ok',404,'The syndication feed https://feeds.test/missing.xml answered 404.');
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
INSERT INTO "syndication_sources" VALUES('23','https://feeds.test/atom.xml','[{"pattern":"**/articles/*","label":"home"}]',1,0,2700000,1800000,900000,'https://hub.test/subscribe');
INSERT INTO "syndication_sources" VALUES('24','https://feeds.test/missing.xml','[{"pattern":"**/articles/*","label":"home"}]',0,1,NULL,NULL,NULL,NULL);
CREATE TABLE tags (position INTEGER NOT NULL PRIMARY KEY, tag TEXT NOT NULL) STRICT;
INSERT INTO "tags" VALUES(0,'schedule:nightly');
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
INSERT INTO "trace_mask_map" VALUES('provenance.jsonl','capture_masked','8943106044907803f63b4a782de05fde58721cc2e96e0ded40e4fa854bac49c8',2067,'kept_output');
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
INSERT INTO "trace_meta" VALUES(1,'when_needed','no_trace','not_needed',NULL,NULL,0,0,0,1,'50adb52a60e1cd6d67e86c5f6d868b161a1941dc00e37465cd03eb7e9ad78cf3');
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
INSERT INTO "usage" VALUES(1,1,10);
INSERT INTO "usage" VALUES(2,1,7);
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
INSERT INTO "usage_totals" VALUES('requests','',17);
CREATE TABLE useful_documents (
            identity TEXT NOT NULL PRIMARY KEY,
            recorded_at INTEGER NOT NULL,
            domain_key TEXT NOT NULL DEFAULT ''
        ) STRICT;
INSERT INTO "useful_documents" VALUES('bc49431c99b430b109127bed36496526',1767603603000,'shop.test');
INSERT INTO "useful_documents" VALUES('bda09ac9f53f06fdfa6915d43db3fbb1',1767603606000,'outlet.test');
INSERT INTO "useful_documents" VALUES('9d49727e8d2e78a763389caa86d1dd35',1767603608770,'shop.test');
CREATE TABLE visited (
            identity TEXT NOT NULL PRIMARY KEY,
            crawl_request TEXT NOT NULL,
            last_seen_at INTEGER
        ) STRICT, WITHOUT ROWID;
INSERT INTO "visited" VALUES('GET https://guarded.test/','4',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/guide','15',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/guide/','16',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=1','5',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=1&ref=a','6',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=2','7',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=2&ref=b','8',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=3','9',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=3&ref=c','10',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/items?n=3&ref=d','17',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/rows?after=r20/sale','18',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/rows?after=r40/sale','19',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/rows?after=r60/sale','20',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/rows?offset=0','11',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/rows?offset=20','12',1767603600000);
INSERT INTO "visited" VALUES('GET https://list.test/rows?offset=40','13',1767603600000);
INSERT INTO "visited" VALUES('GET https://outlet.test/sale','25',NULL);
INSERT INTO "visited" VALUES('GET https://shop.test/','1',1767603600000);
INSERT INTO "visited" VALUES('GET https://shop.test/broken','2',1767603600000);
INSERT INTO "visited" VALUES('GET https://shop.test/pages/1','14',1767603600000);
INSERT INTO "visited" VALUES('key:search-1','3',1767603600000);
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
INSERT INTO "work_item_positions" VALUES(1,25);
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
INSERT INTO "work_items" VALUES('1',1,'https://shop.test/','GET',NULL,NULL,NULL,'home',0,'succeeded',1,0,1,NULL,'shop.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('2',2,'https://shop.test/broken','GET',NULL,NULL,NULL,'product',0,'failed',1,0,1,'deadline_exceeded','shop.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('3',3,'https://api.test/search','POST','{"X-Compat":"1"}','{"Authorization":{"form":"value","placeholder":"api_token","prefix":"Bearer "}}',X'7B2270616765223A317D','home',0,'failed',1,0,1,'secret_unbound','api.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('4',4,'https://guarded.test/','GET',NULL,NULL,NULL,'guarded',0,'blocked',1,0,1,NULL,'guarded.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('5',5,'https://list.test/items?n=1','GET',NULL,NULL,NULL,'listed',0,'failed',1,0,1,'deadline_exceeded','list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('6',6,'https://list.test/items?n=1&ref=a','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('7',7,'https://list.test/items?n=2','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('8',8,'https://list.test/items?n=2&ref=b','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('9',9,'https://list.test/items?n=3','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('10',10,'https://list.test/items?n=3&ref=c','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('11',11,'https://list.test/rows?offset=0','GET',NULL,NULL,NULL,'listed',0,'failed',1,0,1,'deadline_exceeded','list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('12',12,'https://list.test/rows?offset=20','GET',NULL,NULL,NULL,'listed',0,'failed',1,0,1,'deadline_exceeded','list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('13',13,'https://list.test/rows?offset=40','GET',NULL,NULL,NULL,'listed',0,'failed',1,0,1,'deadline_exceeded','list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('14',14,'https://shop.test/pages/1','GET',NULL,NULL,NULL,'home',0,'succeeded',1,0,1,NULL,'shop.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('15',15,'https://list.test/guide','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('16',16,'https://list.test/guide/','GET',NULL,NULL,NULL,'listed',0,'skipped',0,0,0,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('17',17,'https://list.test/items?n=3&ref=d','GET',NULL,NULL,NULL,'',0,'skipped',1,0,1,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('18',18,'https://list.test/rows?after=r20/sale','GET',NULL,NULL,NULL,'',0,'succeeded',1,0,1,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('19',19,'https://list.test/rows?after=r40/sale','GET',NULL,NULL,NULL,'',0,'succeeded',1,0,1,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('20',20,'https://list.test/rows?after=r60/sale','GET',NULL,NULL,NULL,'',0,'succeeded',1,0,1,NULL,'list.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('21',21,'https://maps.test/sitemap.xml','GET',NULL,NULL,NULL,'',0,'succeeded',1,0,1,NULL,'maps.test',0,NULL,3600000);
INSERT INTO "work_items" VALUES('22',22,'https://maps.test/missing.xml','GET',NULL,NULL,NULL,'',0,'failed',1,0,1,NULL,'maps.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('23',23,'https://feeds.test/atom.xml','GET',NULL,NULL,NULL,'',0,'succeeded',1,0,1,NULL,'feeds.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('24',24,'https://feeds.test/missing.xml','GET',NULL,NULL,NULL,'',0,'failed',1,0,1,NULL,'feeds.test',0,NULL,NULL);
INSERT INTO "work_items" VALUES('25',25,'https://outlet.test/sale','GET',NULL,NULL,NULL,'home',1,'succeeded',1,0,1,NULL,'outlet.test',0,25,NULL);
CREATE TABLE yield_endings (
            position INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
            ended_at INTEGER NOT NULL,
            lifecycle TEXT NOT NULL,
            verdict TEXT NOT NULL,
            yield_json TEXT NOT NULL
        ) STRICT;
INSERT INTO "yield_endings" VALUES(1,1767603651361,'finished','verified','{"ended_at":"2026-01-05T09:00:51.361Z","lifecycle":"finished","verdict":"verified","completeness":"incomplete","qualified":3,"status":"passed"}');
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
