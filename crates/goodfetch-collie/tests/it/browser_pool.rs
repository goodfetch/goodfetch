//! A Run's browser pool on Collie's executable over stdio (spec #213's Seam
//! 1, ADR 0040 and ADR 0037's SA-09), through `goodfetch-protocol`'s types:
//! a Run's Sessions share a browser process as browser contexts, up to
//! `governor.browser.contexts_per_process`, never with another Run's; a
//! browser is recycled after its pages, past its memory cap or once idle,
//! each Session's cookies and `localStorage` carried to its replacement, as
//! the Proving ground's record of what each request sent shows; and a
//! browser the pool launched writes its crash dumps where the test's
//! environment names (ADR 0074).
#![cfg_attr(
    not(unix),
    expect(
        dead_code,
        unused_imports,
        reason = "off Unix only the abandoned navigation's test runs: the others count the browser processes `ps` lists"
    )
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test lists processes and the crash-dump folder on its own thread, never an async worker"
)]

#[cfg(unix)]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use goodfetch_protocol::page::{PageOpened, SessionId};
use goodfetch_test_client::{HomeLayout, contexts_created, robots_txt_read, robots_txt_readings};
#[cfg(unix)]
use goodfetch_test_support::skipped_without_gui_session;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use rstest::rstest;
use serde_json::{Map, Value, json};

#[cfg(unix)]
use crate::COLLIE;
#[cfg(unix)]
use crate::borrowed_browser::Lent;
#[cfg(unix)]
use crate::daemon_run::{ANY_PORT, Foreground, opened as daemon_opened, token as daemon_token};
#[cfg(unix)]
use crate::launch::{IDENTITY_CHECKS, reports_once};
#[cfg(unix)]
use crate::needs_you::taking_control::{
    hand_back_expecting, live_view_addr, open_viewer_with_token, take_control,
};
#[cfg(unix)]
use crate::ops::{get as ops_get, ops_token, series as ops_series, unlabelled as ops_unlabelled};
use crate::page::{opened, started_with};
use goodfetch_test_client::Attached;

/// The Proving ground's own seed for these tests.
const SEED: u64 = 235;

/// How long a browser has to start or to exit before the count is taken.
const SETTLE: Duration = Duration::from_secs(30);

/// The Run settings that put `pool` under `governor.browser`.
fn pool(pool: Value) -> Map<String, Value> {
    let mut settings = Map::new();
    let mut governor = Map::new();
    governor.insert("browser".to_owned(), pool);
    settings.insert("governor".to_owned(), Value::Object(governor));
    settings
}

/// The browser processes the test's engine runs: a browser's own helpers
/// (renderers, its GPU and network processes, Linux's zygote) each name the
/// `--type` they are.
#[cfg(unix)]
fn browsers(env: &TestEnv) -> usize {
    crate::page::browser_command_lines(env)
        .iter()
        .filter(|line| !line.contains("--type="))
        .count()
}

/// The number of browser processes once it is `expected`, or after
/// [`SETTLE`] whatever it is then: browsers start and exit on their own
/// time.
#[cfg(unix)]
fn browsers_once(env: &TestEnv, expected: usize) -> usize {
    let deadline = Instant::now() + SETTLE;
    loop {
        let found = browsers(env);
        if found == expected || Instant::now() > deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The files in the test's crash-dump folder and its subfolders, but
/// Crashpad's own settings, once a dump (`.dmp`) is among them, or after
/// [`SETTLE`].
fn crash_dumps(env: &TestEnv) -> Vec<std::path::PathBuf> {
    let deadline = Instant::now() + SETTLE;
    loop {
        let mut found = Vec::new();
        let mut folders = vec![env.crash_dump_folder().to_owned()];
        while let Some(folder) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.file_name().is_some_and(|name| name != "settings.dat") {
                    found.push(path);
                }
            }
        }
        if found.iter().any(|file| is_dump(file)) || Instant::now() > deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether `file` is a minidump, as Crashpad names one.
fn is_dump(file: &std::path::Path) -> bool {
    file.extension().is_some_and(|extension| extension == "dmp")
}

/// A renderer of a browser the pool launched, crashed on purpose through
/// Chromium's own `chrome://crash`, writes its dump into the folder the
/// test's environment names, where teardown would fail the test (#373),
/// and the navigation it crashed under raises `page_crashed` (spec #594's
/// P10), not the `navigation_failed` of the load the browser abandoned.
/// Covers: `operation:page.goto`, `story:5-27`
#[cfg(unix)]
#[test]
fn a_crashed_renderer_of_a_pooled_browser_writes_its_dump_in_the_tests_crash_dump_folder() {
    if skipped_without_gui_session(
        "the headless shell writes no crash dump where the full build writes one",
    ) {
        return;
    }
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(&env, &cache, &proving_ground, "crash", &Map::new(), |_| {});
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "crash" })));

    let crashed = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": "chrome://crash" }),
    );
    let dumps = crash_dumps(&env);
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "crash" }));
    let _ = engine.finish();
    // The dump was the point: it would fail teardown.
    for dump in &dumps {
        std::fs::remove_file(dump).unwrap();
    }

    assert_eq!(
        (
            dumps.iter().filter(|file| is_dump(file)).count(),
            crashed["error"]["data"]["code"].clone()
        ),
        (1, json!("page_crashed")),
        "{dumps:?} {crashed}"
    );
}

/// A navigation the browser abandons on a live renderer, as it does for an
/// answer with no document, raises `navigation_failed` with the browser's
/// `net::ERR_ABORTED`, not the `page_crashed` of a renderer that crashed
/// under it, and the page answers its next navigation.
/// Covers: `operation:page.goto`, `story:5-27`
#[test]
fn a_navigation_abandoned_on_a_live_renderer_raises_navigation_failed_and_the_page_goes_on() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "abandoned",
        &Map::new(),
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "abandoned" })));

    let abandoned = engine.ask(3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("fetch-edge.test", "/no-content") }),
    );
    let next = engine.ask(4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("fetch-edge.test", "/target") }),
    );
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "abandoned" }));
    let _ = engine.finish();

    assert_eq!(
        (
            abandoned["error"]["data"]["code"].clone(),
            abandoned["error"]["data"]["error"].clone(),
            next["result"]["response"]["status"].clone(),
        ),
        (
            json!("navigation_failed"),
            json!("net::ERR_ABORTED"),
            json!(200)
        ),
        "{abandoned} {next}"
    );
}

/// The Session `run.new_session` answered for `run_id`.
fn new_session(engine: &mut Attached, id: i64, run_id: &str) -> SessionId {
    let answer = engine.ask(id, "run.new_session", &json!({ "run_id": run_id }));
    serde_json::from_value(answer["result"]["session_id"].clone())
        .unwrap_or_else(|error| panic!("{error}: {answer}"))
}

/// Opens a page in the Session `session`.
fn page_in(engine: &mut Attached, id: i64, session: &SessionId) -> PageOpened {
    opened(&engine.ask(id, "session.new_page", &json!({ "session_id": session })))
}

/// Loads the storage page on `page` with `mark`, which keeps it in a
/// cookie and in `localStorage` and reports the mark `localStorage` held.
fn store(
    engine: &mut Attached,
    id: i64,
    proving_ground: &ProvingGround,
    page: &PageOpened,
    mark: &str,
) -> Value {
    let url = proving_ground.url("scope.test", &format!("/storage?mark={mark}"));
    engine.ask(
        id,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": url }),
    )["result"]["response"]["status"]
        .clone()
}

/// What the Proving ground received on `scope.test` for targets starting
/// with `prefix`, in arrival order: each one's target and the cookies it
/// sent.
fn storage_requests(proving_ground: &ProvingGround, prefix: &str) -> Vec<(String, Value)> {
    proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scope.test" && request.target.starts_with(prefix))
        .map(|request| (request.target.clone(), json!(request.cookies)))
        .collect()
}

/// `run.new_session` answers once the Session's browser context is made, in
/// a browser launched for it when none of its Run had room, so the browsers
/// are counted as each Run's last answer leaves them, with no wait (#2115).
/// Covers: `story:3-61`, `setting:governor.browser.contexts_per_process`, `operation:run.new_session`
#[cfg(unix)]
#[test]
fn sessions_of_one_run_share_a_browser_process_up_to_its_contexts_and_never_another_runs() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "shared",
        &pool(json!({ "contexts_per_process": 2 })),
        |_| {},
    );

    for id in 2..5 {
        let _ = new_session(&mut engine, id, "shared");
    }
    let one_run = browsers(&env);
    let other = engine.ask(5, "run.start", &json!({ "run_id": "other" }));
    let _ = new_session(&mut engine, 6, "other");
    let two_runs = browsers(&env);
    let _ = engine.ask(7, "run.finish", &json!({ "run_id": "other" }));
    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "shared" }));
    let _ = engine.finish();

    assert_eq!(
        (one_run, other.get("result").is_some(), two_runs),
        (2, true, 3)
    );
}

/// A Session's browser recycled after its pages, or past its memory cap,
/// opens no new page: the Session's next one opens in its replacement,
/// which sends the cookie and finds the `localStorage` and `IndexedDB` the
/// Session kept without sending any request to the site during the move,
/// while the page it left behind stays open there until the Session
/// closes, when the recycled browser closes too.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `setting:governor.browser.memory_cap`, `operation:session.new_page`, `operation:session.close`
#[cfg(unix)]
#[rstest]
#[case::after_its_pages(json!({ "recycle_pages": 1 }))]
#[case::past_its_memory_cap(json!({ "memory_cap": 1 }))]
fn a_recycled_browser_hands_its_session_over_with_its_cookies_and_storage(#[case] limit: Value) {
    let env = TestEnv::new();
    let memory_cap = limit.get("memory_cap").is_some();
    if memory_cap {
        env.user_configuration("governor.sample_interval = 100\n");
    }
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "recycled",
        &pool(limit),
        |_| {},
    );
    let session = new_session(&mut engine, 2, "recycled");

    let first = page_in(&mut engine, 3, &session);
    let stored = store(&mut engine, 4, &proving_ground, &first, "first");
    let first_idb = engine.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": first.page_id,
            "function": "async () => await window.indexedDbFound",
        }),
    )["result"]["value"]
        .clone();
    if memory_cap {
        engine.wait_for_browser_sample("sample-recycled");
    }
    let before_move = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scope.test" && request.target != "/favicon.ico")
        .count();
    let second = page_in(&mut engine, 6, &session);
    let after_move = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scope.test" && request.target != "/favicon.ico")
        .count();
    let carried = store(&mut engine, 7, &proving_ground, &second, "second");
    let second_idb = engine.ask(
        8,
        "page.evaluate",
        &json!({
            "page_id": second.page_id,
            "function": "async () => await window.indexedDbFound",
        }),
    )["result"]["value"]
        .clone();
    let while_left_open = browsers_once(&env, 2);
    let closed = engine.ask(9, "session.close", &json!({ "session_id": session }));
    let once_closed = browsers_once(&env, 0);
    let _ = engine.ask(10, "run.finish", &json!({ "run_id": "recycled" }));
    let _ = engine.finish();

    assert_eq!(
        (
            (stored, carried),
            (first_idb, second_idb),
            after_move - before_move,
            storage_requests(&proving_ground, "/storage?"),
            storage_requests(&proving_ground, "/storage/found")
                .into_iter()
                .map(|(target, _)| target)
                .collect::<Vec<_>>(),
            (while_left_open, &closed["result"], once_closed),
        ),
        (
            (json!(200), json!(200)),
            (json!("none"), json!("first")),
            0,
            vec![
                ("/storage?mark=first".to_owned(), json!([])),
                (
                    "/storage?mark=second".to_owned(),
                    json!([["mark", "first"]])
                ),
            ],
            vec![
                "/storage/found?mark=none".to_owned(),
                "/storage/found?mark=first".to_owned(),
            ],
            (2, &json!({}), 0),
        )
    );
}

const SEED_RICH_IDB: &str = r#"async () => {
    await window.indexedDbFound;
    sessionStorage.setItem("stay", "behind");
    const openDb = (name, version, onUpgrade) => new Promise((resolve, reject) => {
        const req = indexedDB.open(name, version);
        req.onupgradeneeded = () => onUpgrade(req.result);
        req.onsuccess = () => resolve(req.result);
        req.onerror = () => reject(req.error);
    });
    const emptyDb = await openDb("empty_v3", 3, () => {});
    emptyDb.close();

    const emptyNameDb = await openDb("", 1, (conn) => {
        conn.createObjectStore("kv");
    });
    await new Promise((resolve, reject) => {
        const tx = emptyNameDb.transaction(["kv"], "readwrite");
        tx.objectStore("kv").put("empty-name-val", "k");
        tx.oncomplete = () => resolve();
        tx.onerror = () => reject(tx.error);
    });
    emptyNameDb.close();

    const db = await openDb("rich_db", 2, (conn) => {
        const articles = conn.createObjectStore("articles", { keyPath: "id" });
        articles.createIndex("by_slug", "slug", { unique: true });
        articles.createIndex("by_tag", "tags", { multiEntry: true });
        const pairs = conn.createObjectStore("pairs", { keyPath: ["ns", "k"] });
        pairs.createIndex("by_pair", ["kind", "rank"], { unique: false });
        conn.createObjectStore("auto_seq", { autoIncrement: true });
        conn.createObjectStore("typed_kv");
    });
    const singleCycle = {};
    singleCycle.self = singleCycle;
    const multiCycle = { x: 1 };
    multiCycle.self = multiCycle;
    const cycArr = [10];
    cycArr.push(cycArr);
    const cycMap = new Map();
    cycMap.set("self", cycMap);
    cycMap.set(cycMap, "key-self");
    const cycSet = new Set();
    cycSet.add(cycSet);
    const sharedObj = { n: 7 };
    const dag = { first: sharedObj, second: sharedObj };
    const protoOwn = JSON.parse('{"__proto__":{"a":1},"b":2}');
    await new Promise((resolve, reject) => {
        const tx = db.transaction(["articles", "pairs", "auto_seq", "typed_kv"], "readwrite");
        tx.objectStore("articles").put({ id: "a1", slug: "hello", tags: ["rust", "idb"] });
        tx.objectStore("pairs").put({ ns: "s", k: "x", kind: "p", rank: 7 });
        tx.objectStore("auto_seq").put("first", 1);
        tx.objectStore("auto_seq").put("fifth", 5);
        tx.objectStore("typed_kv").put({
            when: new Date(1700000000000),
            pattern: /good\d+/gi,
            bytes: new Uint8Array([1, 2, 255]),
            ints: new Int32Array([-7, 42]),
            raw: new Uint8Array([9, 8]).buffer,
            map: new Map([["m", 3]]),
            set: new Set(["s1", "s2"]),
            big: 9007199254740993n,
            blob: new Blob(["hello-blob"], { type: "text/plain" }),
            undef: undefined,
            nanVal: NaN,
            infVal: Infinity,
            negZero: -0,
            escaped: { "$gfIdbType": "user-data", nested: 1 },
        }, new Date(1700000001000));
        tx.objectStore("typed_kv").put(undefined, new Uint8Array([4, 5]));
        tx.objectStore("typed_kv").put(singleCycle, "singleCycle");
        tx.objectStore("typed_kv").put(multiCycle, "multiCycle");
        tx.objectStore("typed_kv").put(cycArr, "cycArr");
        tx.objectStore("typed_kv").put(cycMap, "cycMap");
        tx.objectStore("typed_kv").put(cycSet, "cycSet");
        tx.objectStore("typed_kv").put(dag, "dag");
        tx.objectStore("typed_kv").put(protoOwn, "protoOwn");
        tx.oncomplete = () => resolve();
        tx.onerror = () => reject(tx.error);
    });
    db.close();
    return true;
}"#;

const VERIFY_RICH_IDB: &str = r#"async () => {
    const storagePrev = await window.indexedDbFound;
    const sessionLeftBehind = sessionStorage.getItem("stay") === null;
    const dbs = (await indexedDB.databases()).map((d) => [d.name, d.version]).sort();
    const openExisting = (name) => new Promise((resolve, reject) => {
        const req = indexedDB.open(name);
        req.onsuccess = () => resolve(req.result);
        req.onerror = () => reject(req.error);
    });
    const reqVal = (r) => new Promise((res, rej) => {
        r.onsuccess = () => res(r.result);
        r.onerror = () => rej(r.error);
    });
    const emptyNameDb = await openExisting("");
    const emptyNameVal = await reqVal(emptyNameDb.transaction(["kv"], "readonly").objectStore("kv").get("k"));
    emptyNameDb.close();
    const db = await openExisting("rich_db");
    const tx = db.transaction(["articles", "pairs", "auto_seq", "typed_kv"], "readwrite");
    const articles = tx.objectStore("articles");
    const bySlug = articles.index("by_slug");
    const byTag = articles.index("by_tag");
    const pairs = tx.objectStore("pairs");
    const byPair = pairs.index("by_pair");
    const autoSeq = tx.objectStore("auto_seq");
    const typedKv = tx.objectStore("typed_kv");
    const schema = {
        articlesKeyPath: articles.keyPath,
        slugUnique: bySlug.unique,
        tagMultiEntry: byTag.multiEntry,
        pairsKeyPath: pairs.keyPath,
        autoInc: autoSeq.autoIncrement,
    };
    const [
        slugRec,
        tagRec,
        pairRec,
        nextAutoKey,
        rich,
        undefRec,
        undefKey,
        singleCycle,
        multiCycle,
        cycArr,
        cycMap,
        cycSet,
        dag,
        protoOwn,
    ] = await Promise.all([
        reqVal(bySlug.get("hello")),
        reqVal(byTag.get("idb")),
        reqVal(byPair.get(["p", 7])),
        reqVal(autoSeq.add("sixth")),
        reqVal(typedKv.get(new Date(1700000001000))),
        reqVal(typedKv.get(new Uint8Array([4, 5]))),
        reqVal(typedKv.getKey(new Uint8Array([4, 5]))),
        reqVal(typedKv.get("singleCycle")),
        reqVal(typedKv.get("multiCycle")),
        reqVal(typedKv.get("cycArr")),
        reqVal(typedKv.get("cycMap")),
        reqVal(typedKv.get("cycSet")),
        reqVal(typedKv.get("dag")),
        reqVal(typedKv.get("protoOwn")),
    ]);
    db.close();
    const blobText = rich.blob instanceof Blob ? await rich.blob.text() : null;
    return {
        storagePrev,
        sessionLeftBehind,
        dbs,
        emptyNameVal,
        schema,
        slugId: slugRec?.id,
        tagId: tagRec?.id,
        pairKey: pairRec?.k,
        nextAutoKey,
        dateMs: rich.when instanceof Date ? rich.when.getTime() : null,
        regexp: rich.pattern instanceof RegExp ? [rich.pattern.source, rich.pattern.flags] : null,
        bytes: rich.bytes instanceof Uint8Array ? Array.from(rich.bytes) : null,
        ints: rich.ints instanceof Int32Array ? Array.from(rich.ints) : null,
        raw: rich.raw instanceof ArrayBuffer ? Array.from(new Uint8Array(rich.raw)) : null,
        mapVal: rich.map instanceof Map ? rich.map.get("m") : null,
        setHas: rich.set instanceof Set ? [rich.set.has("s1"), rich.set.has("s2")] : null,
        big: typeof rich.big === "bigint" ? rich.big.toString() : null,
        blobText,
        blobType: rich.blob instanceof Blob ? rich.blob.type : null,
        hasUndefProp: Object.prototype.hasOwnProperty.call(rich, "undef") && rich.undef === undefined,
        nanOk: Number.isNaN(rich.nanVal),
        infOk: rich.infVal === Infinity,
        negZeroOk: Object.is(rich.negZero, -0),
        escaped: rich.escaped,
        undefRecOk: undefKey !== undefined && undefRec === undefined,
        singleCycleOk: singleCycle.self === singleCycle,
        multiCycleOk: multiCycle.x === 1 && multiCycle.self === multiCycle,
        cycArrOk: Array.isArray(cycArr) && cycArr[0] === 10 && cycArr[1] === cycArr,
        cycMapOk: cycMap instanceof Map && cycMap.get("self") === cycMap && cycMap.get(cycMap) === "key-self",
        cycSetOk: cycSet instanceof Set && cycSet.has(cycSet),
        dagSharedOk: dag.first === dag.second && dag.first.n === 7,
        protoOwnOk: Object.prototype.hasOwnProperty.call(protoOwn, "__proto__")
            && Object.getOwnPropertyDescriptor(protoOwn, "__proto__").value.a === 1
            && protoOwn.a === undefined
            && protoOwn.b === 2,
    };
}"#;

/// Across a recycle, a Session carries full `IndexedDB` structure and
/// structured-clone value types (multiple databases, versions, keyPath,
/// autoIncrement, unique and multiEntry indexes, binary/Date/RegExp/Map/Set/
/// BigInt/Blob/undefined values) without any request reaching the site during
/// the move, while leaving `sessionStorage` behind.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `operation:session.new_page`
#[cfg(unix)]
#[test]
fn a_recycled_browser_carries_indexed_db_schemas_and_types_while_leaving_session_storage_behind() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "idb-rich",
        &pool(json!({ "recycle_pages": 1 })),
        |_| {},
    );
    let session = new_session(&mut engine, 2, "idb-rich");

    let first = page_in(&mut engine, 3, &session);
    let first_status = store(&mut engine, 4, &proving_ground, &first, "seed");
    let seed_written = engine.ask(
        5,
        "page.evaluate",
        &json!({ "page_id": first.page_id, "function": SEED_RICH_IDB }),
    );
    let before_move = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scope.test" && request.target != "/favicon.ico")
        .count();
    let second = page_in(&mut engine, 6, &session);
    let after_move = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scope.test" && request.target != "/favicon.ico")
        .count();
    let second_status = store(&mut engine, 7, &proving_ground, &second, "after");
    let verified = engine.ask(
        8,
        "page.evaluate",
        &json!({ "page_id": second.page_id, "function": VERIFY_RICH_IDB }),
    );
    let _ = engine.ask(9, "run.finish", &json!({ "run_id": "idb-rich" }));
    let _ = engine.finish();

    assert_eq!(
        (
            first_status,
            &seed_written["result"]["value"],
            after_move - before_move,
            second_status,
            &verified["result"]["value"],
        ),
        (
            json!(200),
            &json!(true),
            0,
            json!(200),
            &json!({
                "storagePrev": "seed",
                "sessionLeftBehind": true,
                "dbs": [["", 1], ["empty_v3", 3], ["rich_db", 2], ["storage", 1]],
                "emptyNameVal": "empty-name-val",
                "schema": {
                    "articlesKeyPath": "id",
                    "slugUnique": true,
                    "tagMultiEntry": true,
                    "pairsKeyPath": ["ns", "k"],
                    "autoInc": true,
                },
                "slugId": "a1",
                "tagId": "a1",
                "pairKey": "x",
                "nextAutoKey": 6,
                "dateMs": 1_700_000_000_000_i64,
                "regexp": ["good\\d+", "gi"],
                "bytes": [1, 2, 255],
                "ints": [-7, 42],
                "raw": [9, 8],
                "mapVal": 3,
                "setHas": [true, true],
                "big": "9007199254740993",
                "blobText": "hello-blob",
                "blobType": "text/plain",
                "hasUndefProp": true,
                "nanOk": true,
                "infOk": true,
                "negZeroOk": true,
                "escaped": { "$gfIdbType": "user-data", "nested": 1 },
                "undefRecOk": true,
                "singleCycleOk": true,
                "multiCycleOk": true,
                "cycArrOk": true,
                "cycMapOk": true,
                "cycSetOk": true,
                "dagSharedOk": true,
                "protoOwnOk": true,
            }),
        ),
        "seed={seed_written} verified={verified}"
    );
}

/// The page the engine opens in a Session to read a document's robots.txt
/// moves no Session, whatever its browser reached: the Session stays with
/// the page that is still loading, so what that page writes once the
/// reading reached the site is written before the Session's next page moves
/// it, and is carried.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `setting:governor.browser.memory_cap`, `operation:session.new_page`
#[cfg(unix)]
#[rstest]
#[case::after_its_pages(json!({ "recycle_pages": 1 }))]
#[case::past_its_memory_cap(json!({ "memory_cap": 1 }))]
fn storage_written_after_the_engines_own_page_read_robots_txt_is_carried(#[case] limit: Value) {
    let env = TestEnv::new();
    let memory_cap = limit.get("memory_cap").is_some();
    if memory_cap {
        env.user_configuration("governor.sample_interval = 100\n");
    }
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = pool(limit);
    settings.insert(
        "site_preferences".to_owned(),
        json!({ "read_robots_txt_for_navigation": true }),
    );
    let mut engine = started_with(&env, &cache, &proving_ground, "reading", &settings, |_| {});
    let session = new_session(&mut engine, 2, "reading");
    let first = page_in(&mut engine, 3, &session);
    let stored = store(&mut engine, 4, &proving_ground, &first, "first");
    if memory_cap {
        engine.wait_for_browser_sample("sample-reading");
    }
    robots_txt_read(&env, "reading");

    let written = engine.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": first.page_id,
            "function": "() => { localStorage.setItem(\"mark\", \"after-reading\"); }",
        }),
    );
    let second = page_in(&mut engine, 6, &session);
    let carried = store(&mut engine, 7, &proving_ground, &second, "second");
    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "reading" }));
    let _ = engine.finish();

    assert_eq!(
        (
            (stored, written.get("result").is_some(), carried),
            storage_requests(&proving_ground, "/storage/found")
                .into_iter()
                .map(|(target, _)| target)
                .collect::<Vec<_>>(),
        ),
        (
            (json!(200), true, json!(200)),
            vec![
                "/storage/found?mark=none".to_owned(),
                "/storage/found?mark=after-reading".to_owned(),
            ],
        ),
        "{written}"
    );
}

/// A Session that opens no page past its first and only sends `page.request`
/// is held to its browser's limits all the same, the pages the engine opens
/// for it counting: past them its requests go out of a replacement, with the
/// cookie it kept, while the program's page stays open in the recycled browser.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `setting:governor.browser.memory_cap`, `operation:page.request`
#[cfg(unix)]
#[rstest]
#[case::after_its_pages(json!({ "recycle_pages": 1 }))]
#[case::past_its_memory_cap(json!({ "memory_cap": 1 }))]
fn a_session_that_only_sends_requests_moves_off_its_recycled_browser(#[case] limit: Value) {
    let env = TestEnv::new();
    let memory_cap = limit.get("memory_cap").is_some();
    if memory_cap {
        env.user_configuration("governor.sample_interval = 100\n");
    }
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = pool(limit);
    settings.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    let mut engine = started_with(&env, &cache, &proving_ground, "requests", &settings, |_| {});
    let session = new_session(&mut engine, 2, "requests");
    let page = page_in(&mut engine, 3, &session);
    let stored = store(&mut engine, 4, &proving_ground, &page, "first");
    if memory_cap {
        engine.wait_for_browser_sample("sample-requests");
    }
    let url = proving_ground.url("scope.test", "/storage/found?mark=requested");
    let statuses: Vec<Value> = (5..8)
        .map(|id| {
            engine.ask(
                id,
                "page.request",
                &json!({ "page_id": page.page_id, "url": url }),
            )["result"]["status"]
                .clone()
        })
        .collect();
    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "requests" }));
    let _ = engine.finish();
    let replaced = contexts_created(&env, "requests") >= 2;

    assert_eq!(
        (
            stored,
            statuses,
            replaced,
            storage_requests(&proving_ground, "/storage/found?mark=requested").pop(),
        ),
        (
            json!(200),
            vec![json!(200), json!(200), json!(200)],
            true,
            Some((
                "/storage/found?mark=requested".to_owned(),
                json!([["mark", "first"]])
            )),
        )
    );
}

/// A `page.request` sent while a page of its Session is still navigating
/// leaves the Session where it is, though its browser is past its limits:
/// a move then would capture the Session's storage before that navigation's
/// document wrote it. The stalled-robots host never sends the rest of its
/// robots.txt, so its navigation is still in flight when the request answers.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `operation:page.request`
#[cfg(unix)]
#[test]
fn a_request_while_a_navigation_is_in_flight_moves_no_session() {
    const STALLED: &str = "stalled-robots.access-policy.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = pool(json!({ "recycle_pages": 1 }));
    settings.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    settings.insert(
        "site_preferences".to_owned(),
        json!({ "read_robots_txt_for_navigation": true }),
    );
    let mut engine = started_with(&env, &cache, &proving_ground, "racing", &settings, |_| {});
    let session = new_session(&mut engine, 2, "racing");
    let page = page_in(&mut engine, 3, &session);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "page.goto",
        "params": {
            "page_id": page.page_id,
            "url": proving_ground.url(STALLED, "/robots.txt"),
        },
    }));
    // The engine's page took the robots.txt's body as a stream, which never
    // ends: the document it arrived for has its head, and no `load` comes.
    let reading = traced_once(&env, "racing", "Fetch.takeResponseBodyAsStream");

    let requested = engine.ask(
        5,
        "page.request",
        &json!({
            "page_id": page.page_id,
            "url": proving_ground.url("scope.test", "/storage/found?mark=racing"),
        }),
    );
    let while_navigating = browsers(&env);
    let _ = engine.ask(6, "run.finish", &json!({ "run_id": "racing" }));
    let _ = engine.finish();

    assert_eq!(
        (reading, &requested["result"]["status"], while_navigating),
        (true, &json!(200), 1),
        "{requested}"
    );
}

/// A browser with no open page past `governor.browser.recycle_idle` closes,
/// and the Run's next Session gets a browser launched again.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_idle`, `operation:session.close`
#[cfg(unix)]
#[test]
fn an_idle_browser_closes_and_the_next_session_gets_a_new_one() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "idle",
        &pool(json!({ "recycle_idle": 500 })),
        |_| {},
    );

    let session = new_session(&mut engine, 2, "idle");
    let page = page_in(&mut engine, 3, &session);
    let stored = store(&mut engine, 4, &proving_ground, &page, "idle");
    let while_open = browsers_once(&env, 1);
    let _ = engine.ask(5, "session.close", &json!({ "session_id": session }));
    let once_idle = browsers_once(&env, 0);
    let next = new_session(&mut engine, 6, "idle");
    let next_page = page_in(&mut engine, 7, &next);
    let stored_again = store(&mut engine, 8, &proving_ground, &next_page, "again");
    let relaunched = browsers_once(&env, 1);
    let _ = engine.ask(9, "run.finish", &json!({ "run_id": "idle" }));
    let _ = engine.finish();

    assert_eq!(
        ((stored, stored_again), (while_open, once_idle, relaunched)),
        ((json!(200), json!(200)), (1, 0, 1))
    );
}

/// Whether the Run `run_id`'s trace recorded `method`, once it did, or
/// after [`SETTLE`] whatever it recorded then.
#[cfg(unix)]
fn traced_once(env: &TestEnv, run_id: &str, method: &str) -> bool {
    let deadline = Instant::now() + SETTLE;
    loop {
        let traced = crate::page::traced_methods(env, run_id).contains(method);
        if traced || Instant::now() > deadline {
            return traced;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A Session that closes while the engine's own page still reads its
/// document's robots.txt closes that page with its others, so the browser
/// it held is idle past `governor.browser.recycle_idle` and closes: the
/// stalled-robots host never sends its robots.txt's body, so the read is
/// still waiting on it when the Session closes, far short of its
/// `timeout.navigation`.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_idle`, `operation:session.close`
#[cfg(unix)]
#[test]
fn a_session_closed_while_its_robots_txt_read_waits_leaves_its_browser_idle() {
    const STALLED: &str = "stalled-robots.access-policy.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = pool(json!({ "recycle_idle": 500 }));
    settings.insert("timeout".to_owned(), json!({ "navigation": 120_000 }));
    settings.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    settings.insert(
        "site_preferences".to_owned(),
        json!({ "read_robots_txt_for_navigation": true }),
    );
    let mut engine = started_with(&env, &cache, &proving_ground, "stalled", &settings, |_| {});

    let session = new_session(&mut engine, 2, "stalled");
    let page = page_in(&mut engine, 3, &session);
    let went = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url(STALLED, "/catalog/1") }),
    )["result"]["response"]["status"]
        .clone();
    // The engine's page took the robots.txt's body as a stream, which never
    // ends.
    let reading = traced_once(&env, "stalled", "Fetch.takeResponseBodyAsStream");
    let _ = engine.ask(5, "session.close", &json!({ "session_id": session }));
    let once_idle = browsers_once(&env, 0);
    let _ = engine.ask(6, "run.finish", &json!({ "run_id": "stalled" }));
    let _ = engine.finish();

    assert_eq!((went, reading, once_idle), (json!(200), true, 0));
}

/// A robots.txt read whose body stalls past the Run's
/// `timeout.navigation` broke off: Provenance records the file
/// unreachable, never the start that arrived as the whole file. The
/// stalled-robots host sends its robots.txt's head and the start of its
/// body, then nothing. The short timeout bounds that read, and each
/// command of opening the Session's browser context and its page, but not
/// the browser's launch, which `timeout.launch` bounds (issue 2813), nor
/// the program's own navigation, which takes its own `timeout`.
/// Covers: `setting:timeout.navigation`
#[cfg(unix)]
#[test]
fn a_robots_txt_read_that_stalls_past_the_navigation_timeout_is_unreachable() {
    const STALLED: &str = "stalled-robots.access-policy.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "navigation": 3_000 }));
    settings.insert(
        "site_preferences".to_owned(),
        json!({ "read_robots_txt_for_navigation": true }),
    );
    let mut engine = started_with(&env, &cache, &proving_ground, "stalls", &settings, |_| {});

    let session = new_session(&mut engine, 2, "stalls");
    let page = page_in(&mut engine, 3, &session);
    let went = engine.ask(
        4,
        "page.goto",
        &json!({
            "page_id": page.page_id,
            "url": proving_ground.url(STALLED, "/catalog/1"),
            "timeout": 30_000,
        }),
    )["result"]["response"]["status"]
        .clone();
    let deadline = Instant::now() + SETTLE;
    let mut files: Vec<Value> = Vec::new();
    while files.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        files = robots_txt_readings(&env, "stalls")
            .iter()
            .map(|entry| entry["file"].clone())
            .collect();
    }
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "stalls" }));
    let _ = engine.finish();

    assert_eq!((went, files), (json!(200), vec![json!("unreachable")]));
}

/// A browser is not idle while a Session is seated in it or opens a page
/// there: with `governor.browser.recycle_idle` shorter than any launch,
/// each Session still gets its page instead of a browser recycled before
/// the page opens, again and again.
/// Covers: `story:3-62`, `setting:governor.browser.recycle_idle`, `operation:session.new_page`
#[cfg(unix)]
#[test]
fn a_browser_launching_for_a_session_is_not_idle_before_its_page_opens() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "launching",
        &pool(json!({ "recycle_idle": 1 })),
        |_| {},
    );

    let session = new_session(&mut engine, 2, "launching");
    let page = page_in(&mut engine, 3, &session);
    let stored = store(&mut engine, 4, &proving_ground, &page, "launching");
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "launching" }));
    let _ = engine.finish();

    assert_eq!(stored, json!(200));
}

/// A browser that does not come up within the call's deadline is closed
/// before the call answers its failure, so no launch the call gave up on
/// stays running beside the next one on the same data folder: with
/// `timeout.launch` far shorter than any browser takes to answer, each
/// `run.new_page` raises `deadline_exceeded` naming it, never
/// `timeout.navigation`, which bounds no launch (issue 2813), and no browser
/// is left.
/// Covers: `operation:run.new_page`, `error:deadline_exceeded`, `setting:timeout.launch`
#[cfg(unix)]
#[test]
fn a_browser_that_does_not_come_up_in_time_is_closed_before_the_next_launch() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = Map::new();
    settings.insert("timeout".to_owned(), json!({ "launch": 1, "close": 1_000 }));
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "slow-start",
        &settings,
        |_| {},
    );

    let first = engine.ask(2, "run.new_page", &json!({ "run_id": "slow-start" }));
    let after_first = browsers_once(&env, 0);
    let second = engine.ask(3, "run.new_page", &json!({ "run_id": "slow-start" }));
    let after_second = browsers_once(&env, 0);
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "slow-start" }));
    let _ = engine.finish();

    assert_eq!(
        (
            &first["error"]["data"]["code"],
            &first["error"]["data"]["limit"]["key"],
            &second["error"]["data"]["code"],
            after_first,
            after_second,
        ),
        (
            &json!("deadline_exceeded"),
            &json!("timeout.launch"),
            &json!("deadline_exceeded"),
            0,
            0
        ),
        "{first} {second}"
    );
}

/// The identity seed of each Session the Run's run state keeps, by its
/// position.
fn identity_seeds(env: &TestEnv, run_id: &str) -> Vec<(u32, i64)> {
    let file = HomeLayout::of(env.home()).run_file(run_id);
    let connection = rusqlite::Connection::open(file).unwrap();
    let mut statement = connection
        .prepare("SELECT position, identity_seed FROM page_sessions ORDER BY position")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Each Session draws its own identity seed when it opens, kept in run
/// state, and a recycle leaves it as it was (ADR 0059).
/// Covers: `story:3-62`, `operation:run.new_session`
#[cfg(unix)]
#[test]
fn each_session_keeps_its_own_identity_seed_in_run_state_across_a_recycle() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "seeded",
        &pool(json!({ "recycle_pages": 1 })),
        |_| {},
    );
    let first = new_session(&mut engine, 2, "seeded");
    let _ = new_session(&mut engine, 3, "seeded");
    let before = identity_seeds(&env, "seeded");

    let _ = page_in(&mut engine, 4, &first);
    let _ = page_in(&mut engine, 5, &first);
    let after = identity_seeds(&env, "seeded");
    let _ = engine.ask(6, "run.finish", &json!({ "run_id": "seeded" }));
    let _ = engine.finish();

    assert_eq!(
        (
            before
                .iter()
                .map(|(position, _)| *position)
                .collect::<Vec<_>>(),
            before[0].1 != before[1].1,
            after == before,
        ),
        (vec![1, 2], true, true)
    );
}

/// Top-level browser processes (`!args.contains("--type=")`) belonging to `env`,
/// returned as `(pid, command_line)`.
#[cfg(unix)]
fn main_browsers(env: &TestEnv) -> Vec<(u32, String)> {
    crate::page::browser_processes(env)
        .into_iter()
        .filter(|(_, line)| !line.contains("--type="))
        .collect()
}

/// Starts a foreground Collie Daemon with ops listener, fast governor sampling
/// (100 ms), and Proving ground host routing, returning the Daemon handle, ops
/// listener address, ops bearer token, protocol client, and Daemon token.
#[cfg(unix)]
fn daemon_with_ops_and_site(
    env: &TestEnv,
    cache: &std::path::Path,
    proving_ground: &ProvingGround,
) -> (
    Foreground,
    SocketAddr,
    String,
    goodfetch_test_client::DaemonClient,
    String,
) {
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n\
         ops.address = \"127.0.0.1:0\"\n\
         governor.sample_interval = 100\n\
         storage.low_free = 0\n\
         storage.critical_free = 0\n\
         {}",
        proving_ground.reaching_configuration()
    ));
    let mut daemon = Foreground::start(
        env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let ops = daemon.record("the ops listener serves")["address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let endpoint = daemon.serving();
    let client = daemon_opened(env, &endpoint);
    let ops_tok = ops_token(env);
    let auth_tok = daemon_token(env);
    (daemon, ops, ops_tok, client, auth_tok)
}

/// Recycled browser count for `reason` from `/metrics` (`0.0` when absent).
#[cfg(unix)]
fn recycled_metric(address: SocketAddr, token: &str, reason: &str) -> f64 {
    let (_, text) = ops_get(address, "/metrics", Some(token));
    ops_series(&text)
        .into_iter()
        .find(|(name, labels, _)| {
            name == "goodfetch_browser_recycled_total"
                && labels.iter().any(|(k, v)| k == "reason" && v == reason)
        })
        .map_or(0.0, |(_, _, v)| v.parse::<f64>().unwrap())
}

/// Total recycled browsers across all reasons from `/metrics`.
#[cfg(unix)]
fn total_recycled_metric(address: SocketAddr, token: &str) -> f64 {
    let (_, text) = ops_get(address, "/metrics", Some(token));
    ops_series(&text)
        .into_iter()
        .filter(|(name, _, _)| name == "goodfetch_browser_recycled_total")
        .map(|(_, _, v)| v.parse::<f64>().unwrap())
        .sum()
}

/// A browser past its recycle limit (`recycle_pages` or `memory_cap`) while a
/// person controls one of its pages in the Live view keeps serving that page
/// and opens no replacement browser, and is recycled only once control is
/// handed back (ADR 0040, SA-09).
///
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `setting:governor.browser.memory_cap`
#[cfg(unix)]
#[rstest]
#[case::after_its_pages(json!({ "recycle_pages": 2 }), "pages")]
#[case::past_its_memory_cap(json!({ "memory_cap": 1 }), "memory_cap")]
fn a_browser_held_by_live_view_control_is_recycled_only_after_hand_back(
    #[case] limit: Value,
    #[case] expected_reason: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (mut daemon, ops, ops_tok, mut client, auth_tok) =
        daemon_with_ops_and_site(&env, &cache, &proving_ground);
    let lv_addr = live_view_addr(&mut client);
    let run_id = format!("live-view-hold-{expected_reason}");

    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": pool(limit.clone()) }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let session =
        client.call(2, "run.new_session", &json!({ "run_id": run_id }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let mut viewer = open_viewer_with_token(lv_addr, &auth_tok, &session);
    // For `memory_cap: 1`, take control right after `run.new_session` (while
    // `served == 0`) so page 1's opening atomically acquires `PageHold::Person`
    // before any 100 ms governor sample can judge the browser.
    if limit.get("memory_cap").is_some() {
        take_control(&mut viewer);
    }

    let first =
        client.call(3, "session.new_page", &json!({ "session_id": session }))["result"]["page_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let pid1 = main_browsers(&env)[0].0;
    let loaded = client.call(
        4,
        "page.goto",
        &json!({
            "page_id": first,
            "url": proving_ground.url("scope.test", "/storage?mark=held"),
        }),
    );
    assert_eq!(
        loaded["result"]["response"]["status"],
        json!(200),
        "{loaded}"
    );

    // For `recycle_pages: 2`, take control after page 1 (`served = 1`) before
    // crossing the limit on page 2.
    if limit.get("memory_cap").is_none() {
        take_control(&mut viewer);
    }

    // Cross the recycle limit while control is held.
    if limit.get("memory_cap").is_some() {
        let deadline = Instant::now() + SETTLE;
        while ops_unlabelled(ops, &ops_tok, "goodfetch_browser_memory_bytes")
            .is_none_or(|bytes| bytes <= 0.0)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        // Let at least two more 100 ms governor samples evaluate the over-cap browser.
        std::thread::sleep(Duration::from_millis(300));
    } else {
        let second = client.call(5, "session.new_page", &json!({ "session_id": session }));
        assert!(second.get("result").is_some(), "{second}");
    }

    // Even opening another page while controlled must stay in browser 1, and
    // page 1 must keep serving with zero browser recycles.
    let while_held_page = client.call(6, "session.new_page", &json!({ "session_id": session }));
    assert!(while_held_page.get("result").is_some(), "{while_held_page}");
    let eval_held = client.call(
        7,
        "page.evaluate",
        &json!({ "page_id": first, "function": "() => localStorage.getItem('mark')" }),
    );
    let browsers_while_held = browsers(&env);
    let recycled_while_held = total_recycled_metric(ops, &ops_tok);

    // Hand back control: browser 1 retires immediately on hold release.
    hand_back_expecting(&mut viewer, "automation");
    drop(viewer);

    let deadline = Instant::now() + SETTLE;
    let recycled_after = loop {
        let count = recycled_metric(ops, &ops_tok, expected_reason);
        if count >= 1.0 || Instant::now() >= deadline {
            break count;
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    // Next page moves to replacement browser 2; closing the Session closes the
    // retired browser 1 (`pid1`), and finishing the Run closes the replacement.
    let after_page = client.call(8, "session.new_page", &json!({ "session_id": session }));
    assert!(after_page.get("result").is_some(), "{after_page}");
    let browsers_after_move = browsers_once(&env, 2);
    let _ = client.call(9, "session.close", &json!({ "session_id": session }));
    let pid1_exited = {
        let deadline = Instant::now() + SETTLE;
        loop {
            let gone = !main_browsers(&env).iter().any(|(pid, _)| *pid == pid1);
            if gone || Instant::now() >= deadline {
                break gone;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let _ = client.call(10, "run.finish", &json!({ "run_id": run_id }));
    let browsers_once_finished = browsers_once(&env, 0);
    drop(client);
    daemon.terminate();

    assert_eq!(
        (
            eval_held["result"]["value"].clone(),
            browsers_while_held,
            recycled_while_held == 0.0,
            recycled_after >= 1.0,
            browsers_after_move,
            pid1_exited,
            browsers_once_finished,
        ),
        (json!("held"), 1, true, true, 2, true, 0),
        "eval={eval_held} while={recycled_while_held} after={recycled_after}"
    );
}

/// A Session opened on a Profile directory used in place is relaunched on that
/// exact same directory (a new browser PID using `--user-data-dir=<profile>`)
/// when its browser is recycled, and its writes (`localStorage`, `IndexedDB`,
/// persistent cookies, and session cookies) persist across both the recycle
/// and a subsequent fresh Run on the same Profile directory (ADR 0040, SA-09).
///
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `operation:session.new_page`, `operation:page.close`
#[cfg(unix)]
#[test]
fn a_profile_directory_session_relaunches_in_place_when_recycled_and_persists_writes() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let profile_dir = env.folder().join("in-place-profile");
    let prefs = profile_dir.join("Default").join("Preferences");
    std::fs::create_dir_all(prefs.parent().unwrap()).unwrap();
    std::fs::write(&prefs, "{}").unwrap();
    std::fs::write(profile_dir.join("Last Version"), "135.0.0.0").unwrap();
    let expected_flag = format!("--user-data-dir={}", profile_dir.display());

    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "profile-relaunch",
        &pool(json!({ "recycle_pages": 1 })),
        |_| {},
    );
    let session: SessionId = serde_json::from_value(
        engine.ask(
            2,
            "run.new_session",
            &json!({
                "run_id": "profile-relaunch",
                "source": {
                    "kind": "profile_directory",
                    "path": profile_dir,
                    "browser": "chromium",
                    "domains": ["scope.test"],
                },
            }),
        )["result"]["session_id"]
            .clone(),
    )
    .unwrap();

    let first = page_in(&mut engine, 3, &session);
    let first_browsers = main_browsers(&env);
    assert_eq!(first_browsers.len(), 1, "{first_browsers:?}");
    let (pid1, args1) = &first_browsers[0];
    assert!(
        args1.contains(&expected_flag),
        "expected {expected_flag} in browser 1 args: {args1}"
    );

    let stored1 = store(&mut engine, 4, &proving_ground, &first, "first");
    let first_idb = engine.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": first.page_id,
            "function": "async () => { document.cookie = 'persisted=from-first; Max-Age=3600; Path=/'; return await window.indexedDbFound; }",
        }),
    )["result"]["value"]
        .clone();

    // Closing page 1 lets the retiring in-place browser close cleanly; opening
    // page 2 immediately must serialize behind its exit and relaunch on the
    // exact same Profile directory with a new browser PID.
    let closed1 = engine.ask(6, "page.close", &json!({ "page_id": first.page_id }));
    assert!(closed1.get("result").is_some(), "{closed1}");
    let second = page_in(&mut engine, 7, &session);
    let second_browsers = main_browsers(&env);
    assert_eq!(second_browsers.len(), 1, "{second_browsers:?}");
    let (pid2, args2) = &second_browsers[0];
    assert_ne!(pid1, pid2, "recycle must relaunch a new browser process");
    assert!(
        args2.contains(&expected_flag),
        "expected {expected_flag} in browser 2 args: {args2}"
    );

    let stored2 = store(&mut engine, 8, &proving_ground, &second, "second");
    let second_idb = engine.ask(
        9,
        "page.evaluate",
        &json!({
            "page_id": second.page_id,
            "function": "async () => await window.indexedDbFound",
        }),
    )["result"]["value"]
        .clone();
    let _ = engine.ask(10, "session.close", &json!({ "session_id": session }));
    let _ = engine.ask(11, "run.finish", &json!({ "run_id": "profile-relaunch" }));
    let _ = engine.finish();

    // Reopen the same Profile directory in a fresh Run to confirm writes truly
    // persisted on disk in the directory rather than living only in memory.
    let mut engine2 = started_with(
        &env,
        &cache,
        &proving_ground,
        "profile-reopen",
        &Map::new(),
        |_| {},
    );
    let session2: SessionId = serde_json::from_value(
        engine2.ask(
            2,
            "run.new_session",
            &json!({
                "run_id": "profile-reopen",
                "source": {
                    "kind": "profile_directory",
                    "path": profile_dir,
                    "browser": "chromium",
                    "domains": ["scope.test"],
                },
            }),
        )["result"]["session_id"]
            .clone(),
    )
    .unwrap();
    let third = page_in(&mut engine2, 3, &session2);
    let stored3 = store(&mut engine2, 4, &proving_ground, &third, "third");
    let third_idb = engine2.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": third.page_id,
            "function": "async () => await window.indexedDbFound",
        }),
    )["result"]["value"]
        .clone();
    let _ = engine2.ask(6, "session.close", &json!({ "session_id": session2 }));
    let _ = engine2.ask(7, "run.finish", &json!({ "run_id": "profile-reopen" }));
    let _ = engine2.finish();

    let storage_hits = storage_requests(&proving_ground, "/storage?");
    let cookies_on = |target: &str| -> BTreeMap<String, String> {
        storage_hits
            .iter()
            .find(|(t, _)| t == target)
            .and_then(|(_, cookies)| cookies.as_array())
            .into_iter()
            .flatten()
            .filter_map(|pair| {
                let arr = pair.as_array()?;
                Some((arr[0].as_str()?.to_owned(), arr[1].as_str()?.to_owned()))
            })
            .collect()
    };
    let second_cookies = cookies_on("/storage?mark=second");
    let third_cookies = cookies_on("/storage?mark=third");

    assert_eq!(
        (
            (stored1, stored2, stored3),
            (first_idb, second_idb, third_idb),
            storage_requests(&proving_ground, "/storage/found")
                .into_iter()
                .map(|(target, _)| target)
                .collect::<Vec<_>>(),
            second_cookies.get("mark").map(String::as_str),
            second_cookies.get("persisted").map(String::as_str),
            third_cookies.get("persisted").map(String::as_str),
            prefs.exists(),
        ),
        (
            (json!(200), json!(200), json!(200)),
            (json!("none"), json!("first"), json!("second")),
            vec![
                "/storage/found?mark=none".to_owned(),
                "/storage/found?mark=first".to_owned(),
                "/storage/found?mark=second".to_owned(),
            ],
            Some("first"),
            Some("from-first"),
            Some("from-first"),
            true,
        ),
        "second_cookies={second_cookies:?} third_cookies={third_cookies:?}"
    );
}

/// A Borrowed browser (`cdp_url`) past every pool recycle limit
/// (`recycle_pages`, `memory_cap`, `recycle_idle`, `memory_growth`,
/// `warm_up_pages`) is neither recycled nor counted by the Resource governor
/// (`goodfetch_browser_memory_bytes == 0`, zero `goodfetch_browser_recycled_total`,
/// zero engine-launched pooled browsers, and the Borrowed process stays alive
/// with the same PID; ADRs 0040 and 0056).
///
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `setting:governor.browser.memory_cap`, `setting:governor.browser.recycle_idle`
#[cfg(unix)]
#[test]
fn a_borrowed_browser_past_every_recycle_limit_is_neither_recycled_nor_counted_by_the_governor() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let lent_pid = lent.pid();

    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        format!(
            "version = \"0.1\"\n\n\
             [settings.session]\n\
             allowed_sources = [\"saved_identity\", \"state_file\", \"cookie_header\", \"cdp_url\"]\n\n\
             [settings.session.source]\n\
             kind = \"cdp_url\"\n\
             url = {:?}\n",
            lent.cdp_url
        ),
    )
    .unwrap();

    let (mut daemon, ops, ops_tok, mut client, _) =
        daemon_with_ops_and_site(&env, &cache, &proving_ground);

    let mut run_settings = pool(json!({
        "recycle_pages": 1,
        "memory_cap": 1,
        "recycle_idle": 50,
        "memory_growth": 100,
        "warm_up_pages": 1,
    }));
    run_settings.insert(
        "egress".to_owned(),
        json!({ "private_ranges": ["scope.test"] }),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": "borrowed-pool", "settings": run_settings }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let session = client.call(2, "run.new_session", &json!({ "run_id": "borrowed-pool" }));
    assert!(session.get("result").is_some(), "{session}");
    let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();

    // Open two pages (past `recycle_pages: 1` and `warm_up_pages: 1`).
    let p1 = client.call(3, "session.new_page", &json!({ "session_id": session_id }))["result"]
        ["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r1 = client.call(
        4,
        "page.goto",
        &json!({ "page_id": p1, "url": proving_ground.url("scope.test", "/quiet?mark=one") }),
    );
    let p2 = client.call(5, "session.new_page", &json!({ "session_id": session_id }))["result"]
        ["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r2 = client.call(
        6,
        "page.goto",
        &json!({ "page_id": p2, "url": proving_ground.url("scope.test", "/quiet?mark=two") }),
    );

    // Close both pages and wait past `recycle_idle: 50` and several 100 ms governor samples.
    let _ = client.call(7, "page.close", &json!({ "page_id": p1 }));
    let _ = client.call(8, "page.close", &json!({ "page_id": p2 }));
    std::thread::sleep(Duration::from_millis(350));

    // Open a third page on the exact same Borrowed browser.
    let p3 = client.call(9, "session.new_page", &json!({ "session_id": session_id }))["result"]
        ["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r3 = client.call(
        10,
        "page.goto",
        &json!({ "page_id": p3, "url": proving_ground.url("scope.test", "/quiet?mark=three") }),
    );

    // Wait for at least one governor sample to publish `goodfetch_browser_memory_bytes`.
    let deadline = Instant::now() + SETTLE;
    let browser_memory = loop {
        let value = ops_unlabelled(ops, &ops_tok, "goodfetch_browser_memory_bytes");
        if value.is_some() || Instant::now() >= deadline {
            break value;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let recycled = total_recycled_metric(ops, &ops_tok);
    let pooled_launched = main_browsers(&env)
        .into_iter()
        .filter(|(_, line)| line.contains("browser-data"))
        .count();
    let alive_during_run = lent.is_alive() && lent.pid() == lent_pid;

    let _ = client.call(11, "run.finish", &json!({ "run_id": "borrowed-pool" }));
    drop(client);
    daemon.terminate();
    let alive_after_run = lent.is_alive() && lent.pid() == lent_pid;
    lent.stop();

    assert_eq!(
        (
            r1["result"]["response"]["status"].clone(),
            r2["result"]["response"]["status"].clone(),
            r3["result"]["response"]["status"].clone(),
            alive_during_run,
            alive_after_run,
            pooled_launched,
            browser_memory,
            recycled == 0.0,
        ),
        (
            json!(200),
            json!(200),
            json!(200),
            true,
            true,
            0,
            Some(0.0),
            true,
        ),
        "r1={r1}\nr2={r2}\nr3={r3}\nrecycled={recycled}"
    );
}

/// Fingerprint HTTP headers observed server-side by the Proving ground on
/// `access.localhost`'s `/reports` POST requests after `Accept-CH`.
#[cfg(unix)]
const OBSERVED_FINGERPRINT_HEADERS: [&str; 12] = [
    "user-agent",
    "accept-language",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "sec-ch-ua-full-version-list",
    "sec-ch-ua-platform-version",
    "sec-ch-ua-arch",
    "sec-ch-ua-bitness",
    "sec-ch-ua-model",
    "sec-ch-ua-wow64",
    "sec-ch-ua-form-factors",
];

#[cfg(unix)]
fn observed_report_headers(
    proving_ground: &ProvingGround,
    skip_requests: usize,
) -> BTreeMap<String, String> {
    let wanted: BTreeSet<&str> = OBSERVED_FINGERPRINT_HEADERS.into_iter().collect();
    let received = proving_ground.received_requests().unwrap();
    let mut found = BTreeMap::new();
    for request in received.every().skip(skip_requests).filter(|request| {
        request.host.starts_with("access.localhost") && request.target == "/reports"
    }) {
        for (name, value) in &request.headers {
            let lower = name.to_ascii_lowercase();
            if wanted.contains(lower.as_str()) {
                found.insert(lower, value.clone());
            }
        }
    }
    found
}

/// A `stealth` Session's fingerprint seed carries over a browser recycle as
/// the Proving ground's server-side observations show: the HTTP fingerprint
/// headers (`User-Agent`, `Accept-Language`, low- and high-entropy `Sec-CH-UA`
/// client hints) and the 11 `/identity` script reports the site receives are
/// identical before and after the recycle, alongside `identity_seed` in run
/// state (ADR 0040, #235/#2358).
///
/// Covers: `story:3-62`, `setting:governor.browser.recycle_pages`, `operation:run.new_session`, `operation:session.new_page`
#[cfg(unix)]
#[test]
fn a_recycled_browser_shows_the_same_fingerprint_to_the_site_before_and_after() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut settings = pool(json!({ "recycle_pages": 1 }));
    settings.insert(
        "browser".to_owned(),
        json!({ "access_mode": "stealth", "headless": true }),
    );
    settings.insert(
        "stealth".to_owned(),
        json!({
            "fingerprint_method": "basic",
            "generated_identity": true,
            "human_input": false,
        }),
    );
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "fingerprint-recycle",
        &settings,
        |_| {},
    );
    let session = new_session(&mut engine, 2, "fingerprint-recycle");
    let seed_before = identity_seeds(&env, "fingerprint-recycle");
    let identity_url = proving_ground.url("access.localhost", "/identity");

    // Load `/identity` before the recycle (browser 1) and collect server-side observations.
    let first = page_in(&mut engine, 3, &session);
    let first_status = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": first.page_id, "url": identity_url }),
    )["result"]["response"]["status"]
        .clone();
    let before_all = reports_once(&proving_ground, "/identity", |seen| {
        IDENTITY_CHECKS
            .iter()
            .all(|check| seen.iter().any(|(name, _)| name == check))
    });
    let before_count = before_all.len();
    let before_reports: BTreeMap<String, String> = before_all
        .into_iter()
        .filter(|(name, _)| IDENTITY_CHECKS.contains(&name.as_str()))
        .collect();
    let before_headers = observed_report_headers(&proving_ground, 0);
    let requests_before = proving_ground.received_requests().unwrap().every().count();

    // Open a second page to trigger browser recycle (`recycle_pages: 1`) -> browser 2.
    let second = page_in(&mut engine, 5, &session);
    let while_both_open = browsers_once(&env, 2);
    let second_status = engine.ask(
        6,
        "page.goto",
        &json!({ "page_id": second.page_id, "url": identity_url }),
    )["result"]["response"]["status"]
        .clone();
    let after_all = reports_once(&proving_ground, "/identity", |seen| {
        seen.len() > before_count
            && IDENTITY_CHECKS
                .iter()
                .all(|check| seen[before_count..].iter().any(|(name, _)| name == check))
    });
    let after_reports: BTreeMap<String, String> = after_all[before_count..]
        .iter()
        .filter(|(name, _)| IDENTITY_CHECKS.contains(&name.as_str()))
        .cloned()
        .collect();
    let after_headers = observed_report_headers(&proving_ground, requests_before);
    let seed_after = identity_seeds(&env, "fingerprint-recycle");
    let _ = engine.ask(7, "run.finish", &json!({ "run_id": "fingerprint-recycle" }));
    let _ = engine.finish();

    assert_eq!(
        (
            first_status,
            second_status,
            while_both_open,
            seed_after == seed_before && seed_before.len() == 1,
            before_reports.len(),
            before_reports
                .get("user_agent")
                .is_some_and(|ua| !ua.contains("HeadlessChrome")),
            before_reports == after_reports,
            before_headers.contains_key("user-agent") && before_headers.contains_key("sec-ch-ua"),
            before_headers == after_headers,
        ),
        (
            json!(200),
            json!(200),
            2,
            true,
            IDENTITY_CHECKS.len(),
            true,
            true,
            true,
            true,
        ),
        "before_reports={before_reports:?}\nafter_reports={after_reports:?}\nbefore_headers={before_headers:?}\nafter_headers={after_headers:?}"
    );
}
