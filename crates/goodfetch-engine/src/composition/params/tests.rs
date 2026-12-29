use std::borrow::Cow;
use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::page::read::PageReadParams;
use rstest::rstest;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::Arrived;
use crate::trace::Ids;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Goto {
    url: String,
    #[serde(default)]
    wait: Option<Wait>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Wait {
    ms: u64,
}

#[derive(Debug, Deserialize, PartialEq)]
enum Mode {
    Plain,
    Timed(u64),
}

/// Params read straight into their type, without their `_meta`.
#[test]
fn params_read_as_their_type_without_their_meta() {
    let work = CountedWork::default();
    let arrived = Arrived::new(
        Some(r#"{"url":"https://a.test/","_meta":{"traceparent":"x"},"wait":{"ms":5}}"#),
        &work,
    );
    let params = arrived.params();

    assert_eq!(
        params.read::<Goto>().unwrap(),
        Goto {
            url: "https://a.test/".to_owned(),
            wait: Some(Wait { ms: 5 }),
        }
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kept {
    dataset: String,
    records: Vec<Box<RawValue>>,
}

/// Raw JSON values in the params, as a push's Records, keep their fields
/// in the order written through the strict read, at every depth, which a
/// parsed `Value` would sort.
#[test]
fn raw_values_in_params_keep_their_fields_in_the_order_written() {
    let work = CountedWork::default();
    let arrived = Arrived::new(
        Some(r#"{"dataset":"books","records":[{"title":"Dune","price":9}]}"#),
        &work,
    );

    let kept = arrived.params().read::<Kept>().unwrap();

    assert_eq!(
        (kept.dataset.as_str(), kept.records[0].get()),
        ("books", r#"{"title":"Dune","price":9}"#)
    );
}

/// A struct or a map reads only from an object, at every depth, which
/// serde alone would read from an array or `null` too; a `_meta` inside
/// the params is a member like any other.
#[rstest]
#[case::params_an_array(r#"["https://a.test/"]"#)]
#[case::nested_an_array(r#"{"url":"u","wait":[5]}"#)]
#[case::params_null("null")]
#[case::nested_meta(r#"{"url":"u","wait":{"ms":5,"_meta":{}}}"#)]
#[case::unknown_member(r#"{"url":"u","extra":1}"#)]
#[case::trailing_text(r#"{"url":"u"} 1"#)]
fn params_of_another_shape_are_invalid_params(#[case] json: &str) {
    let work = CountedWork::default();
    let error = Arrived::new(Some(json), &work)
        .params()
        .read::<Goto>()
        .unwrap_err();

    assert_eq!(error.code(), "invalid_params", "{error:?}");
}

/// A `page.read`'s fields read only from objects at every depth, and each
/// `kind` only by its name, as the schema gives them (issue 3324).
#[rstest]
#[case::a_field_an_array(r#"{"t":[{"kind":"css","selector":"h1"}]}"#)]
#[case::a_locator_an_array(r#"{"t":{"locator":["css","h1"]}}"#)]
#[case::a_list_an_array(r#"{"t":{"list":[{"kind":"css","selector":"li"}]}}"#)]
#[case::a_rows_field_an_array(
    r#"{"t":{"rows":{"kind":"css","selector":"li"},"fields":{"a":[{"kind":"css","selector":"a"}]}}}"#
)]
#[case::a_match_an_array(r#"{"t":{"locator":{"kind":"css","selector":"h1"},"match":["(a)"]}}"#)]
#[case::a_locator_kind_by_index(r#"{"t":{"locator":{"kind":1,"selector":"//h1"}}}"#)]
#[case::a_transform_kind_by_index(
    r#"{"t":{"locator":{"kind":"css","selector":"h1"},"transform":{"kind":1,"locale":"fr"}}}"#
)]
fn page_read_fields_the_schema_refuses_are_invalid_params(#[case] fields: &str) {
    let work = CountedWork::default();
    let json = format!(r#"{{"page_id":"page-a","fields":{fields}}}"#);
    let error = Arrived::new(Some(&json), &work)
        .params()
        .read::<PageReadParams>()
        .unwrap_err();

    assert_eq!(error.code(), "invalid_params", "{error:?}");
}

/// The same fields as the schema gives them read.
#[test]
fn page_read_fields_as_the_schema_gives_them_read() {
    let work = CountedWork::default();
    let json = r#"{"page_id":"page-a","fields":{
        "title":{"locator":{"kind":"xpath","selector":"//h1"},"match":{"pattern":"(a)"},"transform":{"kind":"number","locale":"fr"}},
        "links":{"list":{"locator":{"kind":"css","selector":"li"}}},
        "rows":{"rows":{"kind":"css","selector":"li"},"fields":{"a":{"locator":{"kind":"css","selector":"a"}}}}
    }}"#;

    let read = Arrived::new(Some(json), &work)
        .params()
        .read::<PageReadParams>()
        .unwrap();

    assert_eq!(read, serde_json::from_str::<PageReadParams>(json).unwrap());
}

#[test]
fn a_map_reads_only_from_an_object() {
    let work = CountedWork::default();
    let error = Arrived::new(Some("[]"), &work)
        .params()
        .read::<BTreeMap<String, u64>>()
        .unwrap_err();

    assert_eq!(error.code(), "invalid_params");
}

/// An enum reads from its variant's name or a one-member object.
#[rstest]
#[case::unit(r#""Plain""#, Mode::Plain)]
#[case::content(r#"{"Timed":7}"#, Mode::Timed(7))]
fn an_enum_reads_from_its_name_or_one_member(#[case] json: &str, #[case] mode: Mode) {
    let work = CountedWork::default();

    assert_eq!(
        Arrived::new(Some(json), &work)
            .params()
            .read::<Mode>()
            .unwrap(),
        mode
    );
}

/// What an error says names no line and column: the params are one value.
#[test]
fn an_error_names_no_position() {
    let work = CountedWork::default();
    let error = Arrived::new(Some(r#"{"url":7}"#), &work)
        .params()
        .read::<Goto>()
        .unwrap_err();

    let text = error.to_string();
    assert!(!text.contains("line 1"), "{text}");
}

/// Each read of a call's params counts one decode of them (ADR 0140's E1),
/// whether it reads them into their type or not; params never read count
/// none, and a call that sent none reads as `{}`.
#[test]
fn each_read_of_a_calls_params_counts_one_decode() {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(r#"{"url":"https://a.test/","wait":{"ms":5}}"#), &work);
    let params = arrived.params();
    let untouched = work.read(Row::MessageDecodes);

    let read = params.read::<Goto>().map(|goto| goto.url);
    let refused = params.read::<Mode>().is_err();
    let none = Arrived::new(None, &work)
        .params()
        .read::<BTreeMap<String, u64>>();

    assert_eq!((untouched, work.read(Row::MessageDecodes)), (0, 3));
    assert_eq!(read.unwrap(), "https://a.test/");
    assert!(refused);
    assert_eq!(none.unwrap(), BTreeMap::new());
}

/// The params of a page call, which name its page.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OnPage {
    #[expect(dead_code, reason = "read for its page only")]
    page_id: String,
    #[expect(dead_code, reason = "read for its page only")]
    url: String,
}

/// The params of a locator call, whose locator names its page.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OnLocator {
    #[expect(dead_code, reason = "read for its page only")]
    locator: Spot,
}

/// A locator.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spot {
    #[expect(dead_code, reason = "read for its page only")]
    page_id: String,
    #[expect(dead_code, reason = "read for its page only")]
    selector: String,
}

/// Params read for their `url` alone, every other member skipped.
#[derive(Debug, Deserialize)]
struct Loose {
    #[expect(dead_code, reason = "read for its page only")]
    url: String,
}

/// The page `json` names once read as `P` and taken by dispatch, and the
/// decodes that counted.
fn page_after<P: serde::de::DeserializeOwned>(json: &str) -> (Option<String>, u64) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let params = arrived.params();
    params.read::<P>().unwrap();
    params.check_meta().unwrap();
    (
        params.page().map(Cow::into_owned),
        work.read(Row::MessageDecodes),
    )
}

/// The page a call names, by its own `page_id` or its locator's, is found
/// in the one pass that reads the params into the handler's type, whether
/// the type reads those members or skips them; a call's own `page_id` wins
/// over its locator's, and a locator that is no object names none.
#[rstest]
#[case::by_its_page_id(page_after::<OnPage>, r#"{"url":"u","page_id":"page-a"}"#, Some("page-a"))]
#[case::by_its_locator(
    page_after::<OnLocator>,
    r#"{"locator":{"selector":"a","page_id":"page-a"}}"#,
    Some("page-a")
)]
#[case::written_with_an_escape(page_after::<OnPage>, r#"{"page_id":"page-\u0061","url":"u"}"#, Some("page-a"))]
#[case::by_a_page_id_its_type_skips(page_after::<Loose>, r#"{"page_id":"page-a","url":"u"}"#, Some("page-a"))]
#[case::by_a_locator_its_type_skips(
    page_after::<Loose>,
    r#"{"url":"u","locator":{"page_id":"page-a","near":[{"page_id":"page-b"}]}}"#,
    Some("page-a")
)]
#[case::by_a_locator_holding_a_meta(
    page_after::<Loose>,
    r#"{"url":"u","locator":{"_meta":{},"page_id":"page-a"}}"#,
    Some("page-a")
)]
#[case::its_own_before_its_locators(
    page_after::<Loose>,
    r#"{"locator":{"page_id":"page-b"},"page_id":"page-a","url":"u"}"#,
    Some("page-a")
)]
#[case::by_a_locator_that_is_no_object(page_after::<Loose>, r##"{"url":"u","locator":"#go"}"##, None)]
#[case::by_none(page_after::<Loose>, r#"{"url":"u","near":{"page_id":"page-a"}}"#, None)]
fn the_page_a_call_names_is_found_in_the_read_into_its_handlers_type(
    #[case] read: fn(&str) -> (Option<String>, u64),
    #[case] json: &str,
    #[case] page: Option<&str>,
) {
    let (found, decodes) = read(json);

    assert_eq!((found.as_deref(), decodes), (page, 1));
}

/// Params no read went through whole, as those read into a type that
/// passes none of their members, have their page found by dispatch's own
/// read, one decode more; params never read, by that read alone.
#[rstest]
#[case::by_its_page_id(r#"{"page_id":"page-a","url":"u"}"#)]
#[case::by_its_locator(r#"{"url":"u","locator":{"page_id":"page-a"}}"#)]
fn the_page_params_no_read_went_through_name_is_found_by_dispatch(#[case] json: &str) {
    let work = CountedWork::default();
    let skipped = Arrived::new(Some(json), &work);
    skipped.params().read::<serde::de::IgnoredAny>().unwrap();
    let skipped = (
        skipped.params().page().map(Cow::into_owned),
        work.read(Row::MessageDecodes),
    );
    let unread = Arrived::new(Some(json), &work);
    let unread = (
        unread.params().page().map(Cow::into_owned),
        work.read(Row::MessageDecodes),
    );

    assert_eq!(
        (skipped, unread),
        (
            (Some("page-a".to_owned()), 2),
            (Some("page-a".to_owned()), 3)
        )
    );
}

/// The params of a call that names its Run and its Session.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Named {
    run_id: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    count: u32,
}

/// What dispatch takes of `arrived`: its Trace context's `traceparent`
/// and its IDs.
fn taken<'a>(arrived: &Arrived<'a>) -> (Option<String>, Ids<'a>) {
    let preamble = arrived.preamble().unwrap();
    (
        preamble.meta.and_then(|meta| meta.traceparent),
        preamble.ids,
    )
}

/// The read of a request's params into their handler's type finds, in its
/// one pass, what dispatch takes of them: one decode a request (ADR 0140's
/// E1), their `_meta` skipped for the type and their IDs read into it.
#[rstest]
#[case::every_member(
    r#"{"_meta":{"traceparent":"00-0af7"},"run_id":"run-a","session_id":"session-a","count":2}"#,
    Named { run_id: "run-a".to_owned(), session_id: Some("session-a".to_owned()), count: 2 },
    (Some("00-0af7"), [Some("run-a"), Some("session-a")]),
)]
#[case::a_raw_calls_mark(
    r#"{"_meta":{"traceparent":"00-0af7","raw":true},"run_id":"run-a"}"#,
    Named { run_id: "run-a".to_owned(), session_id: None, count: 0 },
    (Some("00-0af7"), [Some("run-a"), None]),
)]
#[case::an_id_written_with_an_escape(
    r#"{"run_id":"run-\u0061","count":2}"#,
    Named { run_id: "run-a".to_owned(), session_id: None, count: 2 },
    (None, [Some("run-a"), None]),
)]
#[case::an_id_that_is_null(
    r#"{"run_id":"run-a","session_id":null}"#,
    Named { run_id: "run-a".to_owned(), session_id: None, count: 0 },
    (None, [Some("run-a"), None]),
)]
fn a_read_into_the_handlers_type_finds_what_dispatch_takes_in_the_same_pass(
    #[case] json: &str,
    #[case] named: Named,
    #[case] dispatch: (Option<&str>, [Option<&str>; 2]),
) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);

    let read = arrived.params().read::<Named>();
    let (traceparent, ids) = taken(&arrived);

    assert_eq!(read.unwrap(), named);
    assert_eq!(
        (traceparent.as_deref(), ids.each_ref().map(Option::as_deref)),
        dispatch
    );
    assert_eq!(work.read(Row::MessageDecodes), 1);
}

/// Params their handler's type refuses, and params nothing read, are read
/// by dispatch for what it takes of them, which counts one more decode;
/// a request that sent no params holds nothing to read.
#[rstest]
#[case::refused_before_the_ids(r#"{"count":"many","run_id":"run-a"}"#, true, 2)]
#[case::refused_after_the_ids(r#"{"run_id":"run-a","count":"many"}"#, true, 2)]
#[case::never_read(r#"{"run_id":"run-a"}"#, false, 1)]
fn params_no_read_went_through_are_read_by_dispatch(
    #[case] json: &str,
    #[case] read: bool,
    #[case] decodes: u64,
) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);

    if read {
        arrived.params().read::<Named>().unwrap_err();
    }
    let (_, ids) = taken(&arrived);
    let none = Arrived::new(None, &work).preamble().unwrap();

    assert_eq!(ids.each_ref().map(Option::as_deref), [Some("run-a"), None]);
    assert_eq!((none.meta, none.ids), (None, [None, None]));
    assert_eq!(work.read(Row::MessageDecodes), decodes);
}

/// An ID that is not the type its handler takes is refused as any member
/// is, in the same words.
#[test]
fn an_id_of_another_type_is_refused_in_serdes_words() {
    let work = CountedWork::default();
    let id = Arrived::new(Some(r#"{"run_id":7}"#), &work)
        .params()
        .read::<Named>()
        .unwrap_err();
    let other = Arrived::new(Some(r#"{"url":7}"#), &work)
        .params()
        .read::<Goto>()
        .unwrap_err();

    assert_eq!(id.to_string().replace("run_id", "url"), other.to_string(),);
}

/// A `_meta` the engine refuses fails the check of what dispatch takes,
/// whether the read into the handler's type went through or not.
#[rstest]
#[case::read(r#"{"run_id":"run-a","_meta":{"baggage":"user=a"}}"#)]
#[case::refused(r#"{"run_id":7,"_meta":[]}"#)]
#[case::a_raw_mark_that_is_no_boolean(r#"{"run_id":"run-a","_meta":{"raw":"yes"}}"#)]
fn a_meta_the_engine_refuses_fails_what_dispatch_takes(#[case] json: &str) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let params = arrived.params();

    let _ = params.read::<Named>();

    let refusal = params.check_meta().unwrap_err();
    assert_eq!(
        (refusal.code(), refusal.to_string().contains("`_meta`")),
        ("invalid_params", true)
    );
    assert!(arrived.preamble().is_err());
}

/// A read that went through to the end of the params without passing
/// their members, as one into a type that ignores them, finds nothing for
/// dispatch: dispatch reads them itself, one decode more, and still
/// refuses a `_meta` it does not take and finds their IDs.
#[rstest]
#[case::a_meta_it_refuses(r#"{"run_id":"run-a","_meta":{"baggage":"user=a"}}"#, None)]
#[case::their_ids(r#"{"run_id":"run-a"}"#, Some([Some("run-a"), None]))]
fn a_read_that_passes_none_of_their_members_leaves_dispatch_its_own_read(
    #[case] json: &str,
    #[case] ids: Option<[Option<&str>; 2]>,
) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);

    arrived.params().read::<serde::de::IgnoredAny>().unwrap();
    let preamble = arrived.preamble().ok();

    assert_eq!(
        preamble
            .as_ref()
            .map(|preamble| preamble.ids.each_ref().map(Option::as_deref)),
        ids
    );
    assert_eq!(work.read(Row::MessageDecodes), 2);
}

/// Decoding `_meta` (`traceparent` and `tracestate`) happens in the single
/// params pass with zero deep copies (`E1.decodes = 1`, `E1.deep_copies = 0`,
/// ADR 0132, ADR 0140, issue 3406).
/// Covers: story:11-138
#[test]
fn meta_decode_counts_one_decode_and_zero_deep_copies_on_e1() {
    let work = CountedWork::default();
    let arrived = Arrived::new(
        Some(
            r#"{"url":"https://a.test/","_meta":{"traceparent":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","tracestate":"vendor=value"}}"#,
        ),
        &work,
    );
    let params = arrived.params();

    let goto = params.read::<Goto>().unwrap();
    let preamble = arrived.preamble().unwrap();

    assert_eq!(goto.url, "https://a.test/");
    let meta = preamble.meta.as_ref().expect("_meta present");
    assert_eq!(
        meta.traceparent.as_deref(),
        Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
    );
    assert_eq!(meta.tracestate.as_deref(), Some("vendor=value"));
    assert_eq!(work.read(Row::MessageDecodes), 1);
    assert_eq!(work.read(Row::MessageDeepCopies), 0);
}

#[rstest]
#[case::typescript("typescript", goodfetch_protocol::connection::Form::Typescript)]
#[case::python("python", goodfetch_protocol::connection::Form::Python)]
#[case::rust("rust", goodfetch_protocol::connection::Form::Rust)]
#[case::cli("cli", goodfetch_protocol::connection::Form::Cli)]
#[case::tool("tool", goodfetch_protocol::connection::Form::Tool)]
#[case::catalog("catalog", goodfetch_protocol::connection::Form::Catalog)]
fn meta_reads_all_four_fields_and_every_form_variant_in_one_pass(
    #[case] form_wire: &str,
    #[case] expected_form: goodfetch_protocol::connection::Form,
) {
    let work = CountedWork::default();
    let json = format!(
        r#"{{"_meta":{{"traceparent":"00-abc","tracestate":"k=v","raw":true,"form":"{form_wire}","acting_for_model":true}},"run_id":"run-a"}}"#
    );
    let arrived = Arrived::new(Some(&json), &work);
    let params = arrived.params();

    let named = params.read::<Named>().unwrap();
    let preamble = arrived.preamble().unwrap();

    assert_eq!(named.run_id, "run-a");
    let meta = preamble.meta.as_ref().expect("_meta present");
    assert_eq!(meta.traceparent.as_deref(), Some("00-abc"));
    assert_eq!(meta.tracestate.as_deref(), Some("k=v"));
    assert!(preamble.raw);
    assert_eq!(preamble.form, Some(expected_form));
    assert!(preamble.acting_for_model);
    assert_eq!(work.read(Row::MessageDecodes), 1);
    assert_eq!(work.read(Row::MessageDeepCopies), 0);
}

/// Spec #4875 / #4935: `acting_for_model` (`true`/`false`) is parsed in one
/// pass with zero deep copies on both the `MetaVisitor` path (`params.read`)
/// and the `parse_simple_meta_only` (`arrived.preamble()` without reading
/// params) path.
/// Covers: `story:4-15`
#[rstest]
#[case::true_flag(true)]
#[case::false_flag(false)]
fn acting_for_model_reads_in_one_pass_on_visitor_and_simple_meta_paths(#[case] flag: bool) {
    let json =
        format!(r#"{{"_meta":{{"form":"tool","acting_for_model":{flag}}},"run_id":"run-a"}}"#);

    let visitor_work = CountedWork::default();
    let arrived = Arrived::new(Some(&json), &visitor_work);
    let named = arrived.params().read::<Named>().unwrap();
    let preamble = arrived.preamble().unwrap();
    assert_eq!(named.run_id, "run-a");
    assert_eq!(
        preamble.form,
        Some(goodfetch_protocol::connection::Form::Tool)
    );
    assert_eq!(preamble.acting_for_model, flag);
    assert_eq!(visitor_work.read(Row::MessageDecodes), 1);
    assert_eq!(visitor_work.read(Row::MessageDeepCopies), 0);

    let simple_work = CountedWork::default();
    let simple = Arrived::new(Some(&json), &simple_work);
    let simple_preamble = simple.preamble().unwrap();
    assert_eq!(
        simple_preamble.form,
        Some(goodfetch_protocol::connection::Form::Tool)
    );
    assert_eq!(simple_preamble.acting_for_model, flag);
    assert_eq!(simple_work.read(Row::MessageDecodes), 1);
    assert_eq!(simple_work.read(Row::MessageDeepCopies), 0);
}

#[test]
fn meta_accepts_null_optionals_empty_object_and_escaped_keys() {
    let work = CountedWork::default();
    let null_opts = Arrived::new(
        Some(r#"{"_meta":{"traceparent":null,"tracestate":null,"form":null},"run_id":"run-a"}"#),
        &work,
    );
    null_opts.params().read::<Named>().unwrap();
    let preamble = null_opts.preamble().unwrap();
    let meta = preamble.meta.expect("_meta present");
    assert_eq!(
        (
            meta.traceparent,
            meta.tracestate,
            preamble.raw,
            preamble.form
        ),
        (None, None, false, None)
    );

    let escaped = Arrived::new(
        Some(
            r#"{"_meta":{"\u0074raceparent":"00-\u0031","r\u0061w":true,"form":"\u0074ool"},"run_id":"run-a"}"#,
        ),
        &work,
    );
    escaped.params().read::<Named>().unwrap();
    let preamble = escaped.preamble().unwrap();
    let meta = preamble.meta.expect("_meta present");
    assert_eq!(meta.traceparent.as_deref(), Some("00-1"));
    assert!(preamble.raw);
    assert_eq!(
        preamble.form,
        Some(goodfetch_protocol::connection::Form::Tool)
    );
}

#[rstest]
#[case::nested_object_for_traceparent(
    r#"{"_meta":{"traceparent":{"nested":[1,2]},"raw":true},"run_id":"run-a"}"#
)]
#[case::nested_array_for_tracestate(r#"{"_meta":{"tracestate":[1,{"k":"v"}]},"run_id":"run-a"}"#)]
#[case::nested_array_for_raw(r#"{"_meta":{"raw":[true]},"run_id":"run-a"}"#)]
#[case::null_for_raw(r#"{"_meta":{"raw":null},"run_id":"run-a"}"#)]
#[case::unknown_form_variant(r#"{"_meta":{"form":"bogus"},"run_id":"run-a"}"#)]
#[case::number_for_form(r#"{"_meta":{"form":123},"run_id":"run-a"}"#)]
#[case::array_for_form(r#"{"_meta":{"form":["tool"]},"run_id":"run-a"}"#)]
#[case::unknown_field_with_nested_value(
    r#"{"_meta":{"baggage":{"nested":[1,2]},"traceparent":"00-1"},"run_id":"run-a"}"#
)]
#[case::non_object_array(r#"{"_meta":[1,{"nested":2}],"run_id":"run-a"}"#)]
#[case::non_object_null(r#"{"_meta":null,"run_id":"run-a"}"#)]
#[case::non_object_number(r#"{"_meta":42,"run_id":"run-a"}"#)]
#[case::non_object_string(r#"{"_meta":"nope","run_id":"run-a"}"#)]
#[case::non_object_bool(r#"{"_meta":true,"run_id":"run-a"}"#)]
#[case::duplicate_traceparent(
    r#"{"_meta":{"traceparent":"a","traceparent":"b"},"run_id":"run-a"}"#
)]
#[case::duplicate_null_then_string(
    r#"{"_meta":{"traceparent":null,"traceparent":"a"},"run_id":"run-a"}"#
)]
#[case::duplicate_raw(r#"{"_meta":{"raw":false,"raw":true},"run_id":"run-a"}"#)]
#[case::duplicate_form(r#"{"_meta":{"form":null,"form":"tool"},"run_id":"run-a"}"#)]
#[case::non_bool_string_for_acting_for_model(
    r#"{"_meta":{"acting_for_model":"true"},"run_id":"run-a"}"#
)]
#[case::null_for_acting_for_model(r#"{"_meta":{"acting_for_model":null},"run_id":"run-a"}"#)]
#[case::duplicate_acting_for_model(
    r#"{"_meta":{"acting_for_model":false,"acting_for_model":true},"run_id":"run-a"}"#
)]
fn malformed_meta_before_required_fields_keeps_deserializer_synchronized(#[case] json: &str) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let params = arrived.params();

    let named = params.read::<Named>().unwrap();
    assert_eq!(named.run_id, "run-a");
    assert_eq!(work.read(Row::MessageDecodes), 1);

    let refusal = params.check_meta().unwrap_err();
    assert_eq!(refusal.code(), "invalid_params");
    assert!(refusal.to_string().contains("`_meta`"), "{refusal}");

    // Second check goes through `scan_noted` and must still refuse `_meta`.
    let second = arrived.preamble().unwrap_err();
    assert_eq!(second.code(), "invalid_params");
    assert!(second.to_string().contains("`_meta`"), "{second}");
}

#[test]
fn duplicate_top_level_meta_uses_last_member_wins() {
    let work = CountedWork::default();
    let bad_then_good = Arrived::new(
        Some(
            r#"{"_meta":{"baggage":{"deep":[1,2]}},"_meta":{"traceparent":"00-ok","raw":true},"run_id":"run-a"}"#,
        ),
        &work,
    );
    let named = bad_then_good.params().read::<Named>().unwrap();
    let preamble = bad_then_good.preamble().unwrap();
    assert_eq!(named.run_id, "run-a");
    assert_eq!(
        preamble.meta.and_then(|meta| meta.traceparent).as_deref(),
        Some("00-ok")
    );
    assert!(preamble.raw);

    let good_then_bad = Arrived::new(
        Some(r#"{"_meta":{"traceparent":"00-ok"},"_meta":{"baggage":"bad"},"run_id":"run-a"}"#),
        &work,
    );
    good_then_bad.params().read::<Named>().unwrap();
    let err = good_then_bad.preamble().unwrap_err();
    assert_eq!(err.code(), "invalid_params");
    assert!(err.to_string().contains("`_meta`"), "{err}");
}

#[test]
fn scan_noted_reads_all_meta_fields_when_handler_ignores_params() {
    let work = CountedWork::default();
    let arrived = Arrived::new(
        Some(
            r#"{"_meta":{"traceparent":"00-scan","tracestate":"v=1","raw":true,"form":"cli"},"run_id":"run-a"}"#,
        ),
        &work,
    );
    arrived.params().read::<serde::de::IgnoredAny>().unwrap();
    let preamble = arrived.preamble().unwrap();
    assert_eq!(
        preamble
            .meta
            .as_ref()
            .and_then(|m| m.traceparent.as_deref()),
        Some("00-scan")
    );
    assert_eq!(
        preamble.meta.as_ref().and_then(|m| m.tracestate.as_deref()),
        Some("v=1")
    );
    assert!(preamble.raw);
    assert_eq!(
        preamble.form,
        Some(goodfetch_protocol::connection::Form::Cli)
    );
    assert_eq!(preamble.ids[0].as_deref(), Some("run-a"));
    assert_eq!(work.read(Row::MessageDecodes), 2);
}

#[rstest]
#[case::unknown_field(r#"{"baggage":"user=a"}"#)]
#[case::duplicate_field(r#"{"traceparent":"a","traceparent":"b"}"#)]
#[case::raw_string(r#"{"raw":"yes"}"#)]
#[case::raw_null(r#"{"raw":null}"#)]
#[case::traceparent_integer(r#"{"traceparent":123}"#)]
#[case::traceparent_sequence(r#"{"traceparent":[1]}"#)]
#[case::traceparent_map(r#"{"traceparent":{}}"#)]
#[case::unknown_form(r#"{"form":"bogus"}"#)]
#[case::form_integer(r#"{"form":123}"#)]
#[case::form_negative(r#"{"form":-1}"#)]
#[case::form_float(r#"{"form":1.5}"#)]
#[case::form_bool(r#"{"form":true}"#)]
#[case::form_sequence(r#"{"form":[]}"#)]
#[case::form_empty_map(r#"{"form":{}}"#)]
#[case::form_map_wrong_unit_value(r#"{"form":{"tool":1}}"#)]
#[case::form_map_unknown_variant(r#"{"form":{"bogus":null}}"#)]
#[case::form_map_trailing_entry(r#"{"form":{"tool":null,"cli":null}}"#)]
fn meta_refusal_message_matches_serde_json_request_meta(#[case] meta_json: &str) {
    let reference =
        serde_json::from_str::<goodfetch_protocol::jsonrpc::RequestMeta>(meta_json).unwrap_err();
    let expected_suffix = super::without_position(&reference);

    let work = CountedWork::default();
    let json = format!(r#"{{"_meta":{meta_json},"run_id":"run-a"}}"#);
    let arrived = Arrived::new(Some(&json), &work);
    arrived.params().read::<Named>().unwrap();
    let actual = arrived.preamble().unwrap_err().to_string();

    assert!(
        actual.ends_with(&expected_suffix),
        "expected error ending with {expected_suffix:?}, got {actual:?}"
    );

    let unread_work = CountedWork::default();
    let unread = Arrived::new(Some(&json), &unread_work);
    let unread_actual = unread.preamble().unwrap_err().to_string();
    assert_eq!(unread_actual, actual);
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Debug, PartialEq)]
struct PreambleSnapshot {
    traceparent: Option<String>,
    tracestate: Option<String>,
    raw: bool,
    form: Option<goodfetch_protocol::connection::Form>,
    ids: [Option<String>; 2],
}

fn snapshot(preamble: super::Preamble<'_>) -> PreambleSnapshot {
    let (traceparent, tracestate) = match preamble.meta {
        Some(meta) => (meta.traceparent, meta.tracestate),
        None => (None, None),
    };
    PreambleSnapshot {
        traceparent,
        tracestate,
        raw: preamble.raw,
        form: preamble.form,
        ids: preamble.ids.map(|id| id.map(Cow::into_owned)),
    }
}

type ErrorSnapshot = (String, String);
type StrictOutcome<P> = (
    Result<P, ErrorSnapshot>,
    Result<PreambleSnapshot, ErrorSnapshot>,
);

fn error_snapshot(error: &crate::call_error::CallError) -> ErrorSnapshot {
    (error.code().to_owned(), error.to_string())
}

/// Runs the `Strict` + `MetaSeed` (with cold `&RawValue` fallback) path directly,
/// bypassing `parse_simple_meta_only`, for exact parity comparisons against the
/// fast path and fallback paths.
fn read_via_strict_meta_seed<P: serde::de::DeserializeOwned>(json: &str) -> StrictOutcome<P> {
    let mut noted = super::Noted::default();
    let mut de = serde_json::Deserializer::from_str(json);
    let mut raw_read = P::deserialize(super::Strict::new(
        &mut de,
        super::Outer::params(&mut noted),
    ))
    .and_then(|value| de.end().map(|()| value));
    if raw_read.is_err() && noted.meta_mode == super::MetaMode::NeedsRawFallback {
        noted = super::Noted::raw_meta();
        let mut fallback_de = serde_json::Deserializer::from_str(json);
        raw_read = P::deserialize(super::Strict::new(
            &mut fallback_de,
            super::Outer::params(&mut noted),
        ))
        .and_then(|value| fallback_de.end().map(|()| value));
    }
    let read = raw_read.map_err(|error| {
        let err = crate::call_error::CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
            super::without_position(&error),
        );
        error_snapshot(&err)
    });
    let preamble = if read.is_ok() && noted.found.whole {
        noted.found.checked()
    } else {
        let mut scan = super::Noted::default();
        let mut scan_de = serde_json::Deserializer::from_str(json);
        let ok = serde::Deserializer::deserialize_any(
            super::Strict::new(&mut scan_de, super::Outer::params(&mut scan)),
            serde::de::IgnoredAny,
        )
        .is_ok();
        if ok {
            scan.found.checked()
        } else if scan.meta_mode == super::MetaMode::NeedsRawFallback {
            let mut raw_scan = super::Noted::raw_meta();
            let mut raw_de = serde_json::Deserializer::from_str(json);
            let raw_ok = serde::Deserializer::deserialize_any(
                super::Strict::new(&mut raw_de, super::Outer::params(&mut raw_scan)),
                serde::de::IgnoredAny,
            )
            .is_ok();
            if raw_ok {
                raw_scan.found.checked()
            } else {
                super::Found::default().checked()
            }
        } else {
            super::Found::default().checked()
        }
    }
    .map(snapshot)
    .map_err(|err| error_snapshot(&err));
    (read, preamble)
}

#[rstest]
#[case::empty_meta(r#"{"_meta":{}}"#, None, None, false)]
#[case::traceparent_and_tracestate(
    r#"{"_meta":{"traceparent":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","tracestate":"vendor=value,other=1"}}"#,
    Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
    Some("vendor=value,other=1"),
    false
)]
#[case::all_three_fields_raw_true(
    r#"{"_meta":{"raw":true,"tracestate":"k=v","traceparent":"00-1"}}"#,
    Some("00-1"),
    Some("k=v"),
    true
)]
#[case::raw_false(r#"{"_meta":{"raw":false}}"#, None, None, false)]
#[case::null_optionals(
    r#"{"_meta":{"traceparent":null,"tracestate":null,"raw":false}}"#,
    None,
    None,
    false
)]
#[case::leading_trailing_and_interior_whitespace(
    " \t\r\n{ \"_meta\" : { \"traceparent\" : \"00-ws\" , \"tracestate\" : \"a=b\" , \"raw\" : true } }\r\n ",
    Some("00-ws"),
    Some("a=b"),
    true
)]
#[case::utf8_and_space_across_swar_chunks(
    r#"{"_meta":{"traceparent":"00-héllo world! 12345678","tracestate":"k=🚀 café"}}"#,
    Some("00-héllo world! 12345678"),
    Some("k=🚀 café"),
    false
)]
fn parse_simple_meta_only_happy_paths_match_strict_meta_seed(
    #[case] json: &str,
    #[case] traceparent: Option<&str>,
    #[case] tracestate: Option<&str>,
    #[case] raw: bool,
) {
    let fast = super::preamble::parse_simple_meta_only(json)
        .expect("expected parse_simple_meta_only fast path to match");
    assert_eq!(fast.traceparent.as_deref(), traceparent);
    assert_eq!(fast.tracestate.as_deref(), tracestate);
    assert_eq!(fast.raw, raw);
    assert_eq!(fast.form, None);

    let (strict_read, strict_preamble) = read_via_strict_meta_seed::<EmptyParams>(json);
    assert_eq!(strict_read, Ok(EmptyParams {}));
    let expected = PreambleSnapshot {
        traceparent: traceparent.map(str::to_owned),
        tracestate: tracestate.map(str::to_owned),
        raw,
        form: None,
        ids: [None, None],
    };
    assert_eq!(strict_preamble, Ok(expected));

    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    assert_eq!(
        arrived.params().read::<EmptyParams>().unwrap(),
        EmptyParams {}
    );
    assert_eq!(Ok(snapshot(arrived.preamble().unwrap())), strict_preamble);
    assert_eq!(work.read(Row::MessageDecodes), 1);

    // Unread path (`scan_noted`) must also take the fast path and match identically.
    let unread_work = CountedWork::default();
    let unread = Arrived::new(Some(json), &unread_work);
    assert_eq!(Ok(snapshot(unread.preamble().unwrap())), strict_preamble);
    assert_eq!(unread_work.read(Row::MessageDecodes), 1);
}

#[rstest]
#[case::empty_object("{}")]
#[case::empty_object_with_whitespace(" \n\t{ }\r\n ")]
#[case::escaped_meta_key(r#"{"\u005fmeta":{"traceparent":"00-1"}}"#)]
#[case::escaped_inner_key(r#"{"_meta":{"\u0074raceparent":"00-1"}}"#)]
#[case::escaped_value(r#"{"_meta":{"traceparent":"00-\u0031","tracestate":"a=\"b\""}}"#)]
#[case::form_present(r#"{"_meta":{"traceparent":"00-1","form":"cli"}}"#)]
#[case::form_null(r#"{"_meta":{"form":null}}"#)]
#[case::extra_top_level_field(r#"{"_meta":{"traceparent":"00-1"},"run_id":"run-a"}"#)]
#[case::extra_top_level_before_meta(r#"{"run_id":"run-a","_meta":{"traceparent":"00-1"}}"#)]
#[case::duplicate_top_level_meta(
    r#"{"_meta":{"traceparent":"00-1"},"_meta":{"traceparent":"00-2"}}"#
)]
#[case::unknown_meta_field(r#"{"_meta":{"baggage":"user=a"}}"#)]
#[case::duplicate_meta_field(r#"{"_meta":{"traceparent":"a","traceparent":"b"}}"#)]
#[case::invalid_raw_null(r#"{"_meta":{"raw":null}}"#)]
#[case::invalid_raw_string(r#"{"_meta":{"raw":"true"}}"#)]
#[case::invalid_traceparent_number(r#"{"_meta":{"traceparent":123}}"#)]
#[case::non_object_meta(r#"{"_meta":[]}"#)]
#[case::trailing_tokens(r#"{"_meta":{}} 1"#)]
#[case::trailing_comma(r#"{"_meta":{"raw":true,}}"#)]
#[case::bad_null_prefix(r#"{"_meta":{"traceparent":nullx}}"#)]
#[case::bad_bool_prefix(r#"{"_meta":{"raw":true1}}"#)]
#[case::control_char_in_value("{\"_meta\":{\"traceparent\":\"00-\x01\"}}")]
#[case::lone_surrogate_value(r#"{"_meta":{"traceparent":"\uD800"}}"#)]
#[case::externally_tagged_form(r#"{"_meta":{"form":{"tool":null}}}"#)]
fn parse_simple_meta_only_fallback_cases_preserve_strict_meta_seed_parity(#[case] json: &str) {
    assert!(
        super::preamble::parse_simple_meta_only(json).is_none(),
        "expected parse_simple_meta_only to fall back for {json:?}"
    );

    let (strict_read, strict_preamble) =
        read_via_strict_meta_seed::<BTreeMap<String, serde_json::Value>>(json);

    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let actual_read = arrived
        .params()
        .read::<BTreeMap<String, serde_json::Value>>()
        .map_err(|err| error_snapshot(&err));
    let actual_preamble = arrived
        .preamble()
        .map(snapshot)
        .map_err(|err| error_snapshot(&err));

    assert_eq!(actual_read, strict_read, "read mismatch for {json:?}");
    assert_eq!(
        actual_preamble, strict_preamble,
        "preamble mismatch for {json:?}"
    );

    // Unread `scan_noted` path must also preserve exact parity.
    let unread_work = CountedWork::default();
    let unread = Arrived::new(Some(json), &unread_work);
    let unread_preamble = unread
        .preamble()
        .map(snapshot)
        .map_err(|err| error_snapshot(&err));
    assert_eq!(
        unread_preamble, strict_preamble,
        "unread preamble mismatch for {json:?}"
    );
}

#[test]
fn parse_simple_meta_only_falls_back_above_1024_bytes_with_parity() {
    let long_tp = "a".repeat(1024);
    let json = format!(r#"{{"_meta":{{"traceparent":"{long_tp}"}}}}"#);
    assert!(json.len() > 1024);
    assert!(super::preamble::parse_simple_meta_only(&json).is_none());

    let (strict_read, strict_preamble) = read_via_strict_meta_seed::<EmptyParams>(&json);
    assert_eq!(strict_read, Ok(EmptyParams {}));

    let work = CountedWork::default();
    let arrived = Arrived::new(Some(&json), &work);
    assert_eq!(
        arrived.params().read::<EmptyParams>().unwrap(),
        EmptyParams {}
    );
    assert_eq!(
        arrived
            .preamble()
            .map(snapshot)
            .map_err(|err| error_snapshot(&err)),
        strict_preamble
    );
}

const META_REFUSAL_PREFIX: &str =
    "`_meta` is an object of `traceparent` and `tracestate`, each a string, and `raw`, a boolean: ";

fn expected_baseline_meta_refusal(meta_json: &str) -> String {
    if !meta_json.starts_with('{') {
        return format!("{META_REFUSAL_PREFIX}it is no object");
    }
    let error =
        serde_json::from_str::<goodfetch_protocol::jsonrpc::RequestMeta>(meta_json).unwrap_err();
    format!("{META_REFUSAL_PREFIX}{}", super::without_position(&error))
}

/// Unread, `IgnoredAny`, and `MAX_IN_FLIGHT` paths decode wire frames that
/// `framing::decode` accepted (including lone UTF-16 surrogates inside
/// `params`) and MUST refuse invalid `_meta` with the exact baseline
/// `` `_meta` is an object of ... `` error rather than silently returning
/// `Ok(Preamble::default())`.
#[rstest]
#[case::lone_high_surrogate_value(r#"{"traceparent":"\uD800"}"#)]
#[case::lone_low_surrogate_value(r#"{"traceparent":"\uDC00"}"#)]
#[case::lone_surrogate_non_object_string(r#""\uD800""#)]
#[case::lone_surrogate_inner_key(r#"{"\uD800":1}"#)]
#[case::out_of_range_float_non_object("1e999")]
#[case::out_of_range_float_value(r#"{"traceparent":1e999}"#)]
fn unread_and_ignored_paths_refuse_lone_surrogate_meta_with_baseline_error(
    #[case] meta_json: &str,
) {
    let line = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"engine.info","params":{{"_meta":{meta_json}}}}}"#
    );
    let crate::framing::Incoming::Request { call, .. } =
        crate::framing::decode(line.into_bytes()).expect("framing keeps RawValue surrogate parity")
    else {
        panic!("expected decoded JSON-RPC request");
    };
    let expected = expected_baseline_meta_refusal(meta_json);

    // Unread (`MAX_IN_FLIGHT` / `arrived.preamble()`) path.
    let unread_work = CountedWork::default();
    let unread = Arrived::new(call.params(), &unread_work);
    let taken_err = unread.params().check_meta().unwrap_err();
    assert_eq!(taken_err.code(), "invalid_params");
    assert_eq!(taken_err.message(), expected);
    let preamble_err = unread.preamble().unwrap_err();
    assert_eq!(preamble_err.code(), "invalid_params");
    assert_eq!(preamble_err.message(), expected);

    // `IgnoredAny` read path.
    let ignored_work = CountedWork::default();
    let ignored = Arrived::new(call.params(), &ignored_work);
    ignored.params().read::<serde::de::IgnoredAny>().unwrap();
    let ignored_taken_err = ignored.params().check_meta().unwrap_err();
    assert_eq!(ignored_taken_err.code(), "invalid_params");
    assert_eq!(ignored_taken_err.message(), expected);
    let ignored_preamble_err = ignored.preamble().unwrap_err();
    assert_eq!(ignored_preamble_err.code(), "invalid_params");
    assert_eq!(ignored_preamble_err.message(), expected);
}

/// `Params::read` defers `_meta` failures (including lone UTF-16 surrogates,
/// out-of-range numbers, and unknown keys before surrogate keys) to `taken()` /
/// `preamble()` so `Handler::new` preserves refusal order (before guards) and
/// the exact `` `_meta` is an object of ... `` prefix without double-counting
/// `E1.decodes`.
#[rstest]
#[case::lone_high_surrogate_value(r#"{"traceparent":"\uD800"}"#)]
#[case::lone_low_surrogate_value(r#"{"traceparent":"\uDC00"}"#)]
#[case::lone_surrogate_non_object_string(r#""\uD800""#)]
#[case::lone_surrogate_inner_key(r#"{"\uD800":1}"#)]
#[case::unknown_field_before_surrogate_key(r#"{"baggage":"x","\uD800":1}"#)]
#[case::out_of_range_float_non_object("1e999")]
#[case::out_of_range_float_value(r#"{"traceparent":1e999}"#)]
fn read_defers_lone_surrogate_meta_refusal_to_taken_and_preamble(#[case] meta_json: &str) {
    let json = format!(r#"{{"_meta":{meta_json},"run_id":"run-a"}}"#);
    let expected = expected_baseline_meta_refusal(meta_json);

    let work = CountedWork::default();
    let arrived = Arrived::new(Some(&json), &work);
    let params = arrived.params();

    let named = params.read::<Named>().unwrap();
    assert_eq!(named.run_id, "run-a");
    assert_eq!(work.read(Row::MessageDecodes), 1);

    let taken_err = params.check_meta().unwrap_err();
    assert_eq!(taken_err.code(), "invalid_params");
    assert_eq!(taken_err.message(), expected);

    // Second check runs through `scan_noted` and must match verbatim.
    let preamble_err = arrived.preamble().unwrap_err();
    assert_eq!(preamble_err.code(), "invalid_params");
    assert_eq!(preamble_err.message(), expected);
}

/// When both `_meta` (with a lone surrogate) and a handler param fail, `read`
/// reports the handler param error while `taken()` / `preamble()` still refuse
/// `_meta` with the baseline prefix regardless of member order.
#[rstest]
#[case::meta_before_bad_param(r#"{"_meta":{"traceparent":"\uD800"},"run_id":7}"#)]
#[case::bad_param_before_meta(r#"{"run_id":7,"_meta":{"traceparent":"\uD800"}}"#)]
fn lone_surrogate_meta_with_invalid_handler_param_preserves_both_errors(#[case] json: &str) {
    let expected_meta = expected_baseline_meta_refusal(r#"{"traceparent":"\uD800"}"#);
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let params = arrived.params();

    let read_err = params.read::<Named>().unwrap_err();
    assert_eq!(read_err.code(), "invalid_params");
    assert!(
        read_err.message().contains("expected a string"),
        "expected handler type error, got {read_err}"
    );

    let taken_err = params.check_meta().unwrap_err();
    assert_eq!(taken_err.code(), "invalid_params");
    assert_eq!(taken_err.message(), expected_meta);
}

/// Duplicate top-level `_meta` keeps last-member-wins even when an earlier
/// `_meta` contains a lone UTF-16 surrogate, on both `Params::read` and unread
/// `scan_noted` paths.
#[rstest]
#[case::surrogate_value_then_valid(
    r#"{"_meta":{"traceparent":"\uD800"},"_meta":{"traceparent":"00-ok"},"run_id":"run-a"}"#
)]
#[case::surrogate_non_object_then_valid(
    r#"{"_meta":"\uD800","_meta":{"traceparent":"00-ok"},"run_id":"run-a"}"#
)]
#[case::surrogate_key_then_valid(
    r#"{"_meta":{"\uD800":1},"_meta":{"traceparent":"00-ok"},"run_id":"run-a"}"#
)]
fn duplicate_meta_last_member_wins_over_earlier_lone_surrogate(#[case] json: &str) {
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let params = arrived.params();

    let named = params.read::<Named>().unwrap();
    assert_eq!(named.run_id, "run-a");
    params.check_meta().unwrap();
    let preamble = arrived.preamble().unwrap();
    assert_eq!(
        preamble.meta.and_then(|meta| meta.traceparent).as_deref(),
        Some("00-ok")
    );
    assert_eq!(preamble.ids[0].as_deref(), Some("run-a"));
    assert_eq!(work.read(Row::MessageDecodes), 1);

    // Unread `scan_noted` path must also preserve last-member-wins.
    let unread_work = CountedWork::default();
    let unread = Arrived::new(Some(json), &unread_work);
    unread.params().check_meta().unwrap();
    let unread_preamble = unread.preamble().unwrap();
    assert_eq!(
        unread_preamble
            .meta
            .and_then(|meta| meta.traceparent)
            .as_deref(),
        Some("00-ok")
    );
    assert_eq!(unread_preamble.ids[0].as_deref(), Some("run-a"));
}

#[test]
fn duplicate_meta_valid_then_lone_surrogate_refuses_last_member() {
    let json =
        r#"{"_meta":{"traceparent":"00-ok"},"_meta":{"traceparent":"\uD800"},"run_id":"run-a"}"#;
    let expected = expected_baseline_meta_refusal(r#"{"traceparent":"\uD800"}"#);

    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let named = arrived.params().read::<Named>().unwrap();
    assert_eq!(named.run_id, "run-a");
    let err = arrived.params().check_meta().unwrap_err();
    assert_eq!(err.code(), "invalid_params");
    assert_eq!(err.message(), expected);

    let unread_work = CountedWork::default();
    let unread = Arrived::new(Some(json), &unread_work);
    let unread_err = unread.preamble().unwrap_err();
    assert_eq!(unread_err.code(), "invalid_params");
    assert_eq!(unread_err.message(), expected);
}

#[test]
fn externally_tagged_form_object_matches_serde_json_request_meta_parity() {
    let json = r#"{"_meta":{"form":{"tool":null}},"run_id":"run-a"}"#;
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);
    let named = arrived.params().read::<Named>().unwrap();
    assert_eq!(named.run_id, "run-a");
    arrived.params().check_meta().unwrap();
    let preamble = arrived.preamble().unwrap();
    assert_eq!(
        preamble.form,
        Some(goodfetch_protocol::connection::Form::Tool)
    );
    assert_eq!(work.read(Row::MessageDecodes), 1);

    let unread_work = CountedWork::default();
    let unread = Arrived::new(Some(json), &unread_work);
    let unread_preamble = unread.preamble().unwrap();
    assert_eq!(
        unread_preamble.form,
        Some(goodfetch_protocol::connection::Form::Tool)
    );
}

/// Spec #4875 / #4939 (ADR 0140): `RawCall` reads `params.page()` after
/// `arrived.preamble()` has already taken the validated preamble. That lookup
/// must reuse the single-pass result rather than re-scanning and doubling
/// `E1.decodes`.
#[test]
fn page_after_preamble_on_raw_model_call_keeps_single_decode() {
    let json = r#"{"_meta":{"raw":true,"form":"tool","acting_for_model":true},"page_id":"page-a","url":"https://site.test/"}"#;
    let work = CountedWork::default();
    let arrived = Arrived::new(Some(json), &work);

    let _ = arrived.params().read::<OnPage>().unwrap();
    let meta = arrived.params().check_meta().unwrap();
    assert!(meta.acting_for_model);
    let preamble = arrived.preamble().unwrap();
    assert!(preamble.raw);
    assert!(preamble.acting_for_model);
    assert_eq!(arrived.params().page().as_deref(), Some("page-a"));
    assert_eq!(work.read(Row::MessageDecodes), 1);
    assert_eq!(work.read(Row::MessageDeepCopies), 0);
}
