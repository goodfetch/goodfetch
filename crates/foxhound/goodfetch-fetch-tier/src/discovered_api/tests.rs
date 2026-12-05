//! Covers: story:5-119
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_engine::response_limits::Limits;
use goodfetch_page::page_value::{ObservedResponse, ResponseObserver};
use goodfetch_protocol::page::PageId;
use rstest::rstest;
use serde_json::{Value, json};
use url::Url;

use super::{Call, Capture, infer};

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

fn call(at: &str, json: Value) -> Call {
    Call { url: url(at), json }
}

/// The URLs a plan replays for `document`, each answered as `answers`
/// says, the next asked for only after the one before was answered.
fn replayed(
    plan: &super::Plan,
    document: &str,
    answers: &dyn Fn(&str) -> Option<Value>,
) -> Vec<String> {
    let mut replay = plan.replay(&url(document));
    let mut asked = Vec::new();
    while let Some(next) = replay.next_call() {
        asked.push(next.to_string());
        assert!(asked.len() < 50, "{asked:?}");
        match answers(next.as_str()) {
            Some(answer) => replay.answered(&answer),
            None => replay.failed(),
        }
    }
    asked
}

/// Pages of a page-number listing: the number counts up in its query, and
/// the path follows the document's; an empty page ends it.
#[test]
fn a_page_number_plan_counts_its_page_up_from_the_first_call_and_follows_the_documents_path() {
    let calls = [
        call(
            "http://t.test/api/scroll/7?page=1",
            json!({ "items": ["a"] }),
        ),
        call(
            "http://t.test/api/scroll/7?page=2",
            json!({ "items": ["b"] }),
        ),
        call(
            "http://t.test/api/scroll/7?page=3",
            json!({ "items": ["c"] }),
        ),
        call(
            "http://t.test/api/scroll/7?page=1",
            json!({ "items": ["a"] }),
        ),
    ];
    let plan = infer(&url("http://t.test/scroll/7"), &calls).unwrap();

    let asked = replayed(&plan, "http://t.test/scroll/8", &|at| {
        Some(match at {
            "http://t.test/api/scroll/8?page=1" => json!({ "items": ["x"] }),
            "http://t.test/api/scroll/8?page=2" => json!({ "items": ["y"] }),
            _ => json!({ "items": [] }),
        })
    });

    assert_eq!(
        asked,
        [
            "http://t.test/api/scroll/8?page=1",
            "http://t.test/api/scroll/8?page=2",
            "http://t.test/api/scroll/8?page=3",
        ]
    );
}

/// A page number in the path counts up as one in the query does.
#[test]
fn a_page_number_in_the_path_counts_up_too() {
    let calls = [
        call("http://t.test/api/feed/1", json!({ "items": [1] })),
        call("http://t.test/api/feed/2", json!({ "items": [2] })),
    ];
    let plan = infer(&url("http://t.test/feed"), &calls).unwrap();

    let asked = replayed(&plan, "http://t.test/feed", &|at| {
        Some(if at.ends_with("/3") {
            json!({ "items": [] })
        } else {
            json!({ "items": [0] })
        })
    });

    assert_eq!(
        asked,
        [
            "http://t.test/api/feed/1",
            "http://t.test/api/feed/2",
            "http://t.test/api/feed/3",
        ]
    );
}

/// A cursor plan takes each call's cursor from where the call before's
/// answer held the one the browser sent, and ends where an answer holds
/// none.
#[test]
fn a_cursor_plan_takes_each_cursor_from_the_answer_before_it() {
    let calls = [
        call(
            "http://t.test/api/cursor/7",
            json!({ "items": ["a"], "page": { "next": "k1" } }),
        ),
        call(
            "http://t.test/api/cursor/7?after=k1",
            json!({ "items": ["b"], "page": { "next": "k2" } }),
        ),
        call(
            "http://t.test/api/cursor/7?after=k2",
            json!({ "items": ["c"], "page": { "next": null } }),
        ),
    ];
    let plan = infer(&url("http://t.test/cursor/7"), &calls).unwrap();

    let asked = replayed(&plan, "http://t.test/cursor/9", &|at| {
        Some(match at {
            "http://t.test/api/cursor/9" => json!({ "items": [1], "page": { "next": "z1" } }),
            "http://t.test/api/cursor/9?after=z1" => {
                json!({ "items": [2], "page": { "next": null } })
            }
            _ => return None,
        })
    });

    assert_eq!(
        asked,
        [
            "http://t.test/api/cursor/9",
            "http://t.test/api/cursor/9?after=z1",
        ]
    );
}

/// One call is replayed as it was, its path following the document's; a
/// failed call ends its series.
#[test]
fn a_single_call_is_replayed_once() {
    let calls = [call(
        "http://t.test/api/signed/7?token=abc",
        json!({ "items": ["a"] }),
    )];
    let plan = infer(&url("http://t.test/signed/7"), &calls).unwrap();

    let asked = replayed(&plan, "http://t.test/signed/7", &|_| None);

    assert_eq!(asked, ["http://t.test/api/signed/7?token=abc"]);
}

/// Calls of one endpoint that follow neither plan leave nothing to
/// replay, and so does a page that made no JSON call.
#[rstest::rstest]
#[case::no_call(Vec::new())]
#[case::unrelated_numbers(vec![
    call("http://t.test/api/items/1", json!({ "items": [1] })),
    call("http://t.test/api/items/5", json!({ "items": [5] })),
])]
#[case::two_values_change(vec![
    call("http://t.test/api/list?page=1&sort=a", json!({ "items": [1] })),
    call("http://t.test/api/list?page=2&sort=b", json!({ "items": [2] })),
])]
fn calls_that_follow_no_plan_give_none(#[case] calls: Vec<Call>) {
    assert_eq!(infer(&url("http://t.test/list"), &calls), None);
}

/// Calls captured in another order than they were made, as their answers'
/// bodies are read one beside another, are put back in order: by page
/// number, or by the chain of cursors.
#[test]
fn calls_captured_out_of_order_are_put_back_in_order() {
    let numbered = [
        call(
            "http://t.test/api/scroll/7?page=2",
            json!({ "items": ["b"] }),
        ),
        call(
            "http://t.test/api/scroll/7?page=1",
            json!({ "items": ["a"] }),
        ),
        call(
            "http://t.test/api/scroll/7?page=3",
            json!({ "items": ["c"] }),
        ),
    ];
    let cursored = [
        call(
            "http://t.test/api/cursor/7?after=k2",
            json!({ "page": { "next": null } }),
        ),
        call(
            "http://t.test/api/cursor/7?after=k1",
            json!({ "page": { "next": "k2" } }),
        ),
        call(
            "http://t.test/api/cursor/7",
            json!({ "page": { "next": "k1" } }),
        ),
    ];

    let pages = infer(&url("http://t.test/scroll/7"), &numbered).unwrap();
    let cursors = infer(&url("http://t.test/cursor/7"), &cursored).unwrap();

    assert_eq!(
        replayed(&pages, "http://t.test/scroll/7", &|at| {
            Some(json!({ "items": if at.ends_with("page=1") { vec![1] } else { vec![] } }))
        }),
        [
            "http://t.test/api/scroll/7?page=1",
            "http://t.test/api/scroll/7?page=2",
        ]
    );
    assert_eq!(
        replayed(&cursors, "http://t.test/cursor/7", &|_| None),
        ["http://t.test/api/cursor/7"]
    );
}

/// JSON `depth` levels deep, its arrays around one object.
fn nested(depth: usize) -> Vec<u8> {
    let arrays = depth - 1;
    format!(
        "{}{{\"next\":\"k1\"}}{}",
        "[".repeat(arrays),
        "]".repeat(arrays)
    )
    .into_bytes()
}

/// What a capture under `network.max_json_depth` `limit` keeps of a JSON
/// answer `depth` levels deep: `true` for its answer, `false` for the call
/// without it.
fn keeps_the_answer(depth: usize, limit: u64) -> bool {
    let capture = Capture::under(Limits {
        max_json_depth: limit,
        ..Limits::default()
    });
    let body = nested(depth);
    let page_id = PageId("page".to_owned());
    let headers = [("content-type".to_owned(), "application/json".to_owned())];
    capture.on_response(
        &ObservedResponse {
            page_id: &page_id,
            request_id: "req-1",
            url: "http://t.test/api",
            method: "GET",
            request_headers: &[],
            request_body: None,
            resource_type: "fetch",
            is_main_frame_document: false,
            from_the_network: true,
            body_length: body.len(),
            status: 200,
            status_text: "OK",
            headers: &headers,
            from_service_worker: false,
        },
        Some(&body),
    );
    let calls = capture.calls();
    assert_eq!(calls.len(), 1, "the call is captured either way");
    !calls[0].json.is_null()
}

/// `network.max_json_depth` decides which answers a capture keeps, up to the
/// ceiling, where a plan's walk of the answer still fits a stack: past 127
/// levels too, where the parser alone gave up, and a call past the depth is
/// kept without its answer, for its replay to refuse.
///
/// Covers: setting:network.max_json_depth
#[rstest]
#[case::within_the_default(128, 128, true)]
#[case::past_the_default(129, 128, false)]
#[case::under_a_raised_depth(129, 129, true)]
#[case::at_the_ceiling(1024, 1024, true)]
#[case::under_a_lowered_depth(4, 3, false)]
fn the_json_depth_decides_which_answers_a_capture_keeps(
    #[case] depth: usize,
    #[case] limit: u64,
    #[case] kept: bool,
) {
    assert_eq!(keeps_the_answer(depth, limit), kept);
}

/// A call captured without its answer, which the browser no longer held,
/// still tells its page number by its URL, and the same call made again
/// brings the answer a cursor plan reads.
#[test]
fn a_call_captured_without_its_answer_still_counts() {
    let numbered = [
        call(
            "http://t.test/api/scroll/7?page=1",
            json!({ "items": ["a"] }),
        ),
        call("http://t.test/api/scroll/7?page=2", Value::Null),
        call(
            "http://t.test/api/scroll/7?page=3",
            json!({ "items": ["c"] }),
        ),
    ];
    let cursored = [
        call("http://t.test/api/cursor/7", Value::Null),
        call("http://t.test/api/cursor/7?after=k1", Value::Null),
        call("http://t.test/api/cursor/7", json!({ "next": "k1" })),
    ];

    assert!(infer(&url("http://t.test/scroll/7"), &numbered).is_some());
    let plan = infer(&url("http://t.test/cursor/7"), &cursored).unwrap();
    let asked = replayed(&plan, "http://t.test/cursor/7", &|at| {
        Some(match at {
            "http://t.test/api/cursor/7" => json!({ "next": "k9" }),
            _ => json!({ "next": null }),
        })
    });
    assert_eq!(
        asked,
        [
            "http://t.test/api/cursor/7",
            "http://t.test/api/cursor/7?after=k9",
        ]
    );
}

/// Only a page-number series past its first call may end cleanly on a failed
/// or non-2xx answer (probing `page + 1` until 404); a first call failing or a
/// cursor call failing breaks the replay instead (ADR 0020).
#[test]
fn can_end_on_failure_holds_only_after_the_first_call_of_a_page_number_series() {
    let once = infer(
        &url("http://t.test/feed"),
        &[call("http://t.test/api/feed/1", json!({ "items": [1] }))],
    )
    .unwrap();
    let mut replay = once.replay(&url("http://t.test/feed"));
    assert!(replay.next_call().is_some());
    assert!(!replay.can_end_on_failure());

    let paged = infer(
        &url("http://t.test/feed"),
        &[
            call("http://t.test/api/feed/1", json!({ "items": [1] })),
            call("http://t.test/api/feed/2", json!({ "items": [2] })),
        ],
    )
    .unwrap();
    let mut replay = paged.replay(&url("http://t.test/feed"));
    assert!(replay.next_call().is_some());
    assert!(
        !replay.can_end_on_failure(),
        "first call must not end cleanly"
    );
    replay.answered(&json!({ "items": [1] }));
    assert!(replay.next_call().is_some());
    assert!(
        replay.can_end_on_failure(),
        "second page-number call may 404"
    );

    let cursored = infer(
        &url("http://t.test/cursor/1"),
        &[
            call("http://t.test/api/cursor/1", json!({ "next": "k1" })),
            call(
                "http://t.test/api/cursor/1?after=k1",
                json!({ "next": null }),
            ),
        ],
    )
    .unwrap();
    let mut replay = cursored.replay(&url("http://t.test/cursor/2"));
    assert!(replay.next_call().is_some());
    assert!(!replay.can_end_on_failure());
    replay.answered(&json!({ "next": "z1" }));
    assert!(replay.next_call().is_some());
    assert!(
        !replay.can_end_on_failure(),
        "cursor call failure breaks replay"
    );
}

/// Replaying a page-number or cursor plan preserves the raw percent-encoding
/// and `+` characters of every unchanged or document-mapped query parameter
/// (`%20` never becomes `+`, `%2f` stays `%2f`, `%7e` stays `%7e`, ADR 0120).
///
/// Covers: story:6-211
#[test]
fn replayed_queries_keep_percent_encoding_and_plus_unchanged() {
    let numbered = [
        call(
            "http://t.test/api/list/1?q=caf%C3%A9&sp=a%20b&plus=c+d&slash=e%2ff&tilde=%7e&page=1",
            json!({ "items": ["a"] }),
        ),
        call(
            "http://t.test/api/list/1?q=caf%C3%A9&sp=a%20b&plus=c+d&slash=e%2ff&tilde=%7e&page=2",
            json!({ "items": ["b"] }),
        ),
    ];
    let page_plan = infer(
        &url("http://t.test/list/1?q=caf%C3%A9&sp=a%20b&plus=c+d&slash=e%2ff&tilde=%7e"),
        &numbered,
    )
    .unwrap();
    let page_asked = replayed(
        &page_plan,
        "http://t.test/list/2?q=%C3%BC&sp=m%20n&plus=p+q&slash=r%2fs&tilde=%7e",
        &|at| {
            Some(if at.ends_with("page=1") {
                json!({ "items": ["x"] })
            } else {
                json!({ "items": [] })
            })
        },
    );

    let cursored = [
        call(
            "http://t.test/api/cursor/1?sp=a%20b&plus=c+d&slash=e%2ff&tilde=%7e",
            json!({ "items": ["a"], "next": "k1" }),
        ),
        call(
            "http://t.test/api/cursor/1?sp=a%20b&plus=c+d&slash=e%2ff&tilde=%7e&after=k1",
            json!({ "items": ["b"], "next": null }),
        ),
    ];
    let cursor_plan = infer(
        &url("http://t.test/cursor/1?sp=a%20b&plus=c+d&slash=e%2ff&tilde=%7e"),
        &cursored,
    )
    .unwrap();
    let cursor_asked = replayed(
        &cursor_plan,
        "http://t.test/cursor/2?sp=m%20n&plus=p+q&slash=r%2fs&tilde=%7e",
        &|at| {
            Some(if at.contains("after=") {
                json!({ "items": ["y"], "next": null })
            } else {
                json!({ "items": ["x"], "next": "z 1&2" })
            })
        },
    );

    assert_eq!(
        (page_asked, cursor_asked),
        (
            vec![
                "http://t.test/api/list/2?q=%C3%BC&sp=m%20n&plus=p+q&slash=r%2fs&tilde=%7e&page=1"
                    .to_owned(),
                "http://t.test/api/list/2?q=%C3%BC&sp=m%20n&plus=p+q&slash=r%2fs&tilde=%7e&page=2"
                    .to_owned(),
            ],
            vec![
                "http://t.test/api/cursor/2?sp=m%20n&plus=p+q&slash=r%2fs&tilde=%7e".to_owned(),
                "http://t.test/api/cursor/2?sp=m%20n&plus=p+q&slash=r%2fs&tilde=%7e&after=z%201%262"
                    .to_owned(),
            ],
        )
    );
}

/// Percent-encoded and `+`-bearing pagination and cursor parameter names
/// (`page%5Bnumber%5D`, `next+page`, `page%5Bcursor%5D`) infer and replay
/// cleanly without looping, duplicating the cursor parameter, or corrupting
/// untouched parameters, and protect `own_query` when the document carries the
/// same parameter name.
///
/// Covers: story:6-211
#[test]
fn encoded_and_plus_pagination_and_cursor_parameter_names_replay_cleanly() {
    // 1. Percent-encoded page-number param name (`page%5Bnumber%5D`), with
    //    the document also carrying `page%5Bnumber%5D` (must not overwrite).
    let bracket_numbered = [
        call(
            "http://t.test/api/items/1?sp=a%20b&page%5Bnumber%5D=1",
            json!({ "items": ["a"] }),
        ),
        call(
            "http://t.test/api/items/1?sp=a%20b&page%5Bnumber%5D=2",
            json!({ "items": ["b"] }),
        ),
    ];
    let bracket_plan = infer(
        &url("http://t.test/items/1?sp=a%20b&page%5Bnumber%5D=1"),
        &bracket_numbered,
    )
    .unwrap();
    let bracket_asked = replayed(
        &bracket_plan,
        "http://t.test/items/2?sp=m%20n&page%5Bnumber%5D=9",
        &|at| {
            Some(if at.ends_with("page%5Bnumber%5D=1") {
                json!({ "items": ["x"] })
            } else {
                json!({ "items": [] })
            })
        },
    );

    // 2. `+`-bearing page-number param name (`next+page`).
    let plus_numbered = [
        call(
            "http://t.test/api/feed/1?slash=e%2ff&next+page=1",
            json!({ "items": ["a"] }),
        ),
        call(
            "http://t.test/api/feed/1?slash=e%2ff&next+page=2",
            json!({ "items": ["b"] }),
        ),
    ];
    let plus_plan = infer(&url("http://t.test/feed/1?slash=e%2ff"), &plus_numbered).unwrap();
    let plus_asked = replayed(&plus_plan, "http://t.test/feed/2?slash=r%2fs", &|at| {
        Some(if at.ends_with("next+page=1") {
            json!({ "items": ["x"] })
        } else {
            json!({ "items": [] })
        })
    });

    // 3. Percent-encoded cursor param name (`page%5Bcursor%5D`) with a cursor
    //    value containing spaces/special characters, replayed across 3 calls so
    //    the previous cursor entry must be replaced rather than duplicated.
    let encoded_cursored = [
        call(
            "http://t.test/api/cursor/1?sp=a%20b",
            json!({ "items": ["a"], "next": "k 1/2" }),
        ),
        call(
            "http://t.test/api/cursor/1?sp=a%20b&page%5Bcursor%5D=k+1%2F2",
            json!({ "items": ["b"], "next": "k 2/2" }),
        ),
        call(
            "http://t.test/api/cursor/1?sp=a%20b&page%5Bcursor%5D=k+2%2F2",
            json!({ "items": ["c"], "next": null }),
        ),
    ];
    let cursor_plan = infer(&url("http://t.test/cursor/1?sp=a%20b"), &encoded_cursored).unwrap();
    let cursor_asked = replayed(&cursor_plan, "http://t.test/cursor/2?sp=m%20n", &|at| {
        Some(match at {
            "http://t.test/api/cursor/2?sp=m%20n" => json!({ "items": ["x"], "next": "z 1&2" }),
            "http://t.test/api/cursor/2?sp=m%20n&page%5Bcursor%5D=z%201%262" => {
                json!({ "items": ["y"], "next": "z 3" })
            }
            _ => json!({ "items": ["z"], "next": null }),
        })
    });

    assert_eq!(
        (bracket_asked, plus_asked, cursor_asked),
        (
            vec![
                "http://t.test/api/items/2?sp=m%20n&page%5Bnumber%5D=1".to_owned(),
                "http://t.test/api/items/2?sp=m%20n&page%5Bnumber%5D=2".to_owned(),
            ],
            vec![
                "http://t.test/api/feed/2?slash=r%2fs&next+page=1".to_owned(),
                "http://t.test/api/feed/2?slash=r%2fs&next+page=2".to_owned(),
            ],
            vec![
                "http://t.test/api/cursor/2?sp=m%20n".to_owned(),
                "http://t.test/api/cursor/2?sp=m%20n&page%5Bcursor%5D=z%201%262".to_owned(),
                "http://t.test/api/cursor/2?sp=m%20n&page%5Bcursor%5D=z%203".to_owned(),
            ],
        )
    );
}

/// When a sample document encodes query parameters with `%20` or lowercase hex
/// (`?q=hello%20world&filter%5btag%5d=a%2fb`) and its script constructs API
/// calls with `URLSearchParams` (`+` for spaces, uppercase hex), replay still
/// recognizes the matching parameters and substitutes the next document's raw
/// encoded values untouched (ADR 0120).
///
/// Covers: story:6-211
#[test]
fn url_search_params_encoding_differences_still_map_document_parameters() {
    let calls = [
        call(
            "http://t.test/api/search?q=hello+world&filter%5Btag%5D=a%2Fb&keep=x%7ey&page=1",
            json!({ "items": ["a"] }),
        ),
        call(
            "http://t.test/api/search?q=hello+world&filter%5Btag%5D=a%2Fb&keep=x%7ey&page=2",
            json!({ "items": ["b"] }),
        ),
    ];
    let plan = infer(
        &url("http://t.test/search?q=hello%20world&filter%5btag%5d=a%2fb"),
        &calls,
    )
    .unwrap();

    let asked = replayed(
        &plan,
        "http://t.test/search?q=foo%20bar&filter%5btag%5d=c%2fd",
        &|at| {
            Some(if at.ends_with("page=1") {
                json!({ "items": ["x"] })
            } else {
                json!({ "items": [] })
            })
        },
    );

    assert_eq!(
        asked,
        [
            "http://t.test/api/search?q=foo%20bar&filter%5Btag%5D=c%2fd&keep=x%7ey&page=1",
            "http://t.test/api/search?q=foo%20bar&filter%5Btag%5D=c%2fd&keep=x%7ey&page=2",
        ]
    );
}
