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
INSERT INTO "batch_deliveries" VALUES(1,0,'1',1,'outcome',0,'{"kind":"admitted","crawl_request_id":"1"}','[{"dataset":"pages","sequence":1}]',X'0102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F20');
INSERT INTO "batch_deliveries" VALUES(2,1,'1',1,'outcome',0,'{"kind":"duplicate_of","original_crawl_request_id":"1","original_position":0,"proof":{"matched_identity":"https://shop.test/"}}','[{"dataset":"pages","sequence":1}]',X'2122232425262728292A2B2C2D2E2F303132333435363738393A3B3C3D3E3F40');
INSERT INTO "batch_deliveries" VALUES(3,2,NULL,NULL,'refused',0,'{"kind":"refused","reason":"max_segment_repeats"}','[]',X'4142434445464748494A4B4C4D4E4F505152535455565758595A5B5C5D5E5F60');
INSERT INTO "batch_deliveries" VALUES(4,3,NULL,NULL,'invalid_input',0,'{"kind":"invalid_input","reason":"invalid URL"}','[]',X'6162636465666768696A6B6C6D6E6F707172737475767778797A7B7C7D7E7F80');
CREATE TABLE batch_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            owner_principal TEXT NOT NULL,
            owner_account_id TEXT,
            detached INTEGER NOT NULL DEFAULT 0,
            default_label TEXT NOT NULL DEFAULT 'page'
        );
INSERT INTO "batch_meta" VALUES(1,'os_user','acct_compat',0,'page');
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
INSERT INTO "batch_positions" VALUES(0,'https://shop.test/','{"kind":"admitted","crawl_request_id":"1"}','1',NULL,NULL,NULL,NULL,1);
INSERT INTO "batch_positions" VALUES(1,'https://SHOP.test:443/','{"kind":"duplicate_of","original_crawl_request_id":"1","original_position":0,"proof":{"matched_identity":"https://shop.test/"}}',NULL,'1','https://shop.test/',NULL,NULL,2);
INSERT INTO "batch_positions" VALUES(2,'https://shop.test/more/more/more/','{"kind":"refused","reason":"max_segment_repeats"}',NULL,NULL,NULL,'max_segment_repeats',NULL,3);
INSERT INTO "batch_positions" VALUES(3,'not-a-url','{"kind":"invalid_input","reason":"invalid URL"}',NULL,NULL,NULL,NULL,'invalid URL',4);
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
CREATE TABLE datasets (
            name TEXT NOT NULL PRIMARY KEY,
            position INTEGER NOT NULL,
            schema TEXT,
            schema_hash TEXT,
            key TEXT NOT NULL
        ) STRICT, WITHOUT ROWID;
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
INSERT INTO "effect_journal" VALUES(1,'',NULL,NULL,'refund',0,'uncertain',NULL,'interrupted','Input.dispatchMouseEvent','2026-01-05T09:00:01Z',NULL,NULL,NULL);
INSERT INTO "effect_journal" VALUES(2,'1','https://shop.test/item/1','item','payment',0,'reconciled',NULL,'failed_after_send','Input.dispatchKeyEvent','2026-01-05T09:00:02Z',NULL,'ada','2026-01-05T09:00:03Z');
INSERT INTO "effect_journal" VALUES(3,'',NULL,NULL,'receipt',1,'done','{"order":"A-1"}',NULL,NULL,NULL,'2026-01-05T09:00:51.361Z',NULL,NULL);
CREATE TABLE effect_secret (id INTEGER PRIMARY KEY CHECK (id = 1), secret BLOB NOT NULL) STRICT;
INSERT INTO "effect_secret" VALUES(1,X'00356A9FD4093E73A8DD12477CB1E61B5085BAEF24598EC3F82D6297CC01366B');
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
INSERT INTO "key_values" VALUES('cursor','{"page":2,"seen":[1,null]}',NULL,NULL,NULL);
INSERT INTO "key_values" VALUES('note',NULL,X'6869','text/plain',NULL);
INSERT INTO "key_values" VALUES('archive',NULL,NULL,'application/octet-stream',1);
CREATE TABLE labels (
            name TEXT NOT NULL PRIMARY KEY,
            declaration TEXT NOT NULL
        ) STRICT;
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
INSERT INTO "notification_deliveries" VALUES('evt_compat_1','ops-webhook','waiting',1,1,1767603605000,'timeout',NULL,NULL);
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
CREATE TABLE payload_labels (
            label TEXT NOT NULL PRIMARY KEY,
            schema TEXT,
            hash TEXT
        ) STRICT, WITHOUT ROWID;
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
INSERT INTO "plugin_change_acceptances" VALUES(2,'pager','sha256:0000000000000000000000000000000000000000000000000000000000000000','sha256:0000000000000000000000000000000000000000000000000000000000000001','2026-01-05T09:00:04Z');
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
INSERT INTO "raw_cdp_attaches" VALUES('page-1.lend-1','page-1','session-1','work-1','2026-01-05T09:00:01Z','closed','2026-01-05T09:00:02Z');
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
INSERT INTO "record_drop_counts" VALUES('links','stale',1);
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
INSERT INTO "run" VALUES('aborted','collie','collie','os_user',1,'{}','stopped','{"kind":"abort","by":"client"}','needs_review','incomplete','2026-01-05T09:00:51.361Z','2026-01-05T09:00:51.361Z','sha256:0227dc879fda140d','[{"key":"tls.accept_invalid_certs","value":{"intranet.test":null},"layer":"run","origin":"settings"}]',8,NULL,'sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca','2026-10-22T23:42:37Z','{"plugins":{}}','{"tls.accept_invalid_certs":"fb151afa1058e5b7c55e8f8b06f37bad0d945e4dd6d52f380a963aa9c40ba451"}',0,NULL,NULL,NULL,'{"run_id":"aborted","lifecycle":"stopped","stop_reason":{"kind":"abort","by":"client"},"verdict":"needs_review","verdict_reasons":[{"code":"uncertain_effects","message":"1 Effect(s) left uncertain: a person says whether each happened.","count":1}],"completeness":"incomplete","completeness_reasons":[{"code":"stopped","message":"It stopped early: aborted by its Client."}],"started_at":"2026-01-05T09:00:51.361Z","ended_at":"2026-01-05T09:00:51.361Z","usage":{"model":{"calls":0,"tokens":0,"input_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0,"reasoning_tokens":0,"price":null},"browser_time":0,"proxy_bytes":0,"requests":0,"limits":[{"scope":{"kind":"install","id":""},"usage_kind":"requests","amount":1000,"left":983,"set_by":"client"}]},"weakened":[{"key":"tls.accept_invalid_certs","value":{"intranet.test":null},"layer":"run","origin":"settings"}],"policy_version":"sha256:0227dc879fda140d","plugins":[{"name":"inline-extract","form":"sdk_handler","kind":"extract","network_level":"unconfined","confinement":"unconfined"},{"name":"pager","form":"process","origin":"third_party","digest":"sha256:0000000000000000000000000000000000000000000000000000000000000001","network_level":"direct","confinement":"full"}],"clean_up_rules":{"version":"sha256:2b7bfe856b15b1e787a33e34c456e4cc96231510bcbe64e4de121ae177f11aca","published_at":"2026-10-22T23:42:37Z"},"uncertain_effects":[{"entry":"1","key":"refund","request":null,"reason":"interrupted","first_command":"Input.dispatchMouseEvent","since":"2026-01-05T09:00:01Z"}]}','synced',X'6D0EEAE1C44F5FA3F11D7A923482CDE0',1);
CREATE TABLE run_file_chunks (sha256 TEXT NOT NULL, offset INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY (sha256, offset)) STRICT;
CREATE TABLE run_files (position INTEGER NOT NULL PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, sha256 TEXT NOT NULL, size INTEGER NOT NULL) STRICT;
INSERT INTO "run_files" VALUES(1,'key_value','archive','0c280d2dabe72e62b308ead79e22caa4c65190dee1ae11c102fd1aa0a86989d2',1048578);
CREATE TABLE run_key (
    id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    wrapped BLOB NOT NULL,
    key_reference TEXT NOT NULL
) STRICT;
INSERT INTO "run_key" VALUES(1,X'0100254A6F94B9DE03284D7297BCE1062B50759ABFE4092E53789DC2E70C31567BA0C5EA0F34597EA3C8ED12375C81A6CBF0153A5F84A9CEF3183D6287ACD1F61B40658AAFD4F91E43','secretfile:run-state-key');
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
INSERT INTO "run_plugins" VALUES('pager','process',NULL,'third_party','sha256:0000000000000000000000000000000000000000000000000000000000000001','direct','full','[]');
INSERT INTO "run_plugins" VALUES('inline-extract','sdk_handler','extract',NULL,NULL,'unconfined','unconfined','[]');
CREATE TABLE scope (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            strategy TEXT NOT NULL,
            include TEXT NOT NULL,
            exclude TEXT NOT NULL
        ) STRICT;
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
INSERT INTO "tags" VALUES(0,'manual');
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
INSERT INTO "trace_mask_map" VALUES('segment-000001.jsonl','capture_masked','64527639821b3b7bc52b6080e37503d907a688b5a8e975fceacac8d8ff78c7c2',250,'kept_output');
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
INSERT INTO "trace_meta" VALUES(1,'when_needed',NULL,NULL,NULL,NULL,0,1,1,1,'23edcb55cd1cd5ecec2c55f1ee053889424bb5e5e42e8b38f8025783094e53e9');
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
INSERT INTO "trace_segments" VALUES(1,'trace/segment-000001.jsonl',1,2,2,250,1,0);
CREATE TABLE trap_link_suspected (
            work_item TEXT NOT NULL PRIMARY KEY,
            revealable INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
CREATE TABLE unclean (id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1)) STRICT;
CREATE TABLE url_fragments (
            scope TEXT NOT NULL PRIMARY KEY,
            keeps INTEGER NOT NULL
        ) STRICT;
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
INSERT INTO "warc_files" VALUES(1,'compat-run-00001.warc.gz',1024);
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
