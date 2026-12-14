use std::collections::BTreeMap;

use goodfetch_engine::settings::{Layers, Resolved, Values, resolve};
use goodfetch_fetch_tier::LabelSettings;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::hook::{CrawlHookDeclaration, CrawlHookStage};
use goodfetch_protocol::settings::{RunOrigin, SettingsLayer};
use serde_json::{Value, json};

use super::Hooks;

fn resolved(run: Value) -> Resolved {
    let Value::Object(run) = run else {
        panic!("settings are a table");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &run, Product::Foxhound).unwrap(),
        ..Layers::default()
    };
    resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap()
}

fn hook(name: &str, stage: CrawlHookStage, labels: Option<&[&str]>) -> CrawlHookDeclaration {
    CrawlHookDeclaration {
        name: name.to_owned(),
        stage,
        labels: labels.map(|labels| labels.iter().map(|&label| label.to_owned()).collect()),
        datasets: None,
    }
}

fn labels(declared: &[(&str, Value)]) -> LabelSettings {
    LabelSettings::of(
        &declared
            .iter()
            .map(|(name, settings)| {
                (
                    (*name).to_owned(),
                    LabelDeclaration {
                        payload: None,
                        settings: settings.as_object().cloned().unwrap_or_default(),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>(),
    )
    .unwrap()
}

/// A Record goes through the Record stage's Hooks in the order declared,
/// scoped by Labels and Datasets alike, with no priority.
#[test]
fn a_record_goes_through_the_hooks_its_label_and_dataset_reach_in_declared_order() {
    let mut products_only = hook("price", CrawlHookStage::BeforeRecordCommit, None);
    products_only.datasets = Some(vec!["products".to_owned()]);
    let hooks = Hooks::of(
        vec![
            hook("stamp", CrawlHookStage::BeforeRecordCommit, None),
            products_only,
            hook(
                "detail_only",
                CrawlHookStage::BeforeRecordCommit,
                Some(&["detail"]),
            ),
            hook("sign", CrawlHookStage::BeforeRecordCommit, None),
        ],
        &resolved(json!({})),
        LabelSettings::default().hook_timeouts(),
        &goodfetch_counted_work::CountedWork::default(),
    );

    let names = |label, dataset| {
        hooks
            .on_record(label, dataset)
            .map(|hook| hook.name.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (names("detail", "products"), names("list", "reviews")),
        (
            vec!["stamp", "price", "detail_only", "sign"],
            vec!["stamp", "sign"]
        )
    );
}

/// A Hook's call waits under its Label's own `timeout.hook`, set at the
/// run layer from the crawl's settings, else under the Run's.
///
/// Covers: `setting:timeout.hook`
#[test]
fn a_hook_waits_under_its_labels_timeout_else_the_runs() {
    let declared = labels(&[("detail", json!({ "timeout": { "hook": 50 } }))]);
    let hooks = Hooks::of(
        Vec::new(),
        &resolved(json!({ "timeout": { "hook": 2_000 } })),
        declared.hook_timeouts(),
        &goodfetch_counted_work::CountedWork::default(),
    );

    let limit = |label| {
        let limit = hooks.deadline(label).limit();
        (limit.value.clone(), limit.layer, limit.origin)
    };
    assert_eq!(
        (limit("detail"), limit("list")),
        (
            (json!(50), SettingsLayer::Run, Some(RunOrigin::Settings)),
            (json!(2_000), SettingsLayer::Run, None),
        )
    );
}

/// Each stage's chain holds its own Hooks, in the order declared, each
/// reaching the requests of its Labels only; a stage none is declared at,
/// or none reaches for a Label, has none to call.
#[test]
fn each_request_and_page_stage_keeps_its_hooks_in_order_scoped_by_label() {
    let detail: Option<&[&str]> = Some(&["detail"]);
    let hooks = Hooks::of(
        vec![
            hook("sign", CrawlHookStage::BeforeRequest, None),
            hook("look", CrawlHookStage::AfterResponse, detail),
            hook("seal", CrawlHookStage::BeforeRequest, detail),
            hook("ready", CrawlHookStage::PageReady, None),
            hook("stamp", CrawlHookStage::BeforeRecordCommit, None),
        ],
        &resolved(json!({})),
        LabelSettings::default().hook_timeouts(),
        &goodfetch_counted_work::CountedWork::default(),
    );
    let names = |stage, label| -> Vec<_> {
        hooks
            .on_request(&stage, label)
            .map(|hook| hook.name.as_str())
            .collect()
    };

    assert_eq!(
        (
            names(CrawlHookStage::BeforeRequest, "detail"),
            names(CrawlHookStage::BeforeRequest, "list"),
            names(CrawlHookStage::AfterResponse, "list"),
            names(CrawlHookStage::BeforeNavigation, "detail"),
            names(CrawlHookStage::PageReady, "list"),
        ),
        (
            vec!["sign", "seal"],
            vec!["sign"],
            Vec::<&str>::new(),
            Vec::<&str>::new(),
            vec!["ready"],
        )
    );
}

/// A navigation or after-response Hook keeps the Labels it reaches from
/// racing their tiers: a race's first request may win with no navigation,
/// and is judged before it wins. A before-request Hook lets them race.
#[test]
fn a_navigation_or_after_response_hook_keeps_its_labels_from_racing() {
    let hooks = |declared| {
        Hooks::of(
            declared,
            &resolved(json!({})),
            LabelSettings::default().hook_timeouts(),
            &goodfetch_counted_work::CountedWork::default(),
        )
    };
    let scoped = hooks(vec![
        hook("sign", CrawlHookStage::BeforeRequest, None),
        hook("steer", CrawlHookStage::AfterNavigation, Some(&["detail"])),
        hook("look", CrawlHookStage::AfterResponse, Some(&["listing"])),
    ]);
    let everywhere = hooks(vec![hook("steer", CrawlHookStage::BeforeNavigation, None)]);

    assert_eq!(
        (
            scoped.lets_race("detail"),
            scoped.lets_race("listing"),
            scoped.lets_race("list"),
            everywhere.lets_race("list"),
        ),
        (false, false, true, false)
    );
}

fn validation_fixture() -> (
    BTreeMap<String, LabelDeclaration>,
    LabelSettings,
    goodfetch_dataset::Datasets,
    Resolved,
) {
    use goodfetch_dataset::Datasets;
    use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;

    let mut declared_labels = BTreeMap::new();
    declared_labels.insert(
        "http_only".to_owned(),
        LabelDeclaration {
            payload: None,
            settings: json!({ "fetch": { "tier": "http" } })
                .as_object()
                .unwrap()
                .clone(),
        },
    );
    declared_labels.insert(
        "browser_ok".to_owned(),
        LabelDeclaration {
            payload: None,
            settings: json!({ "fetch": { "tier": "browser" } })
                .as_object()
                .unwrap()
                .clone(),
        },
    );
    let label_settings = LabelSettings::of(&declared_labels).unwrap();
    let datasets = Datasets::declare(&[DatasetDeclaration {
        name: "books".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    (
        declared_labels,
        label_settings,
        datasets,
        resolved(json!({})),
    )
}

/// Covers: `error:hook_duplicate`, `error:hook_ineffective`
#[test]
fn validate_refuses_duplicate_names_empty_scopes_and_unknown_handles() {
    let (declared_labels, label_settings, datasets, run_settings) = validation_fixture();
    let check = |hooks: &[CrawlHookDeclaration]| {
        super::validate(
            hooks,
            &declared_labels,
            &datasets,
            &label_settings,
            &run_settings,
        )
    };

    assert_eq!(
        check(&[
            hook("sign", CrawlHookStage::BeforeRequest, None),
            hook("sign", CrawlHookStage::AfterResponse, None),
        ])
        .unwrap_err()
        .code(),
        "hook_duplicate"
    );
    assert_eq!(
        check(&[hook("empty", CrawlHookStage::BeforeRequest, Some(&[]))])
            .unwrap_err()
            .code(),
        "hook_ineffective"
    );
    let mut empty_ds_hook = hook("empty_ds", CrawlHookStage::BeforeRecordCommit, None);
    empty_ds_hook.datasets = Some(Vec::new());
    assert_eq!(
        check(&[empty_ds_hook]).unwrap_err().code(),
        "hook_ineffective"
    );
    assert_eq!(
        check(&[hook(
            "bad_lbl",
            CrawlHookStage::BeforeRequest,
            Some(&["ghost"])
        )])
        .unwrap_err()
        .code(),
        "label_unknown"
    );
    let mut bad_ds = hook("bad_ds", CrawlHookStage::BeforeRecordCommit, None);
    bad_ds.datasets = Some(vec!["ghost".to_owned()]);
    assert_eq!(
        check(&[bad_ds.clone()]).unwrap_err().code(),
        "dataset_unknown"
    );
    // Even when a crawl declares zero Datasets, scoping a Hook to a Dataset
    // must fail `dataset_unknown` (never skip validation).
    let no_datasets = goodfetch_dataset::Datasets::declare(&[]).unwrap();
    assert_eq!(
        super::validate(
            &[bad_ds],
            &declared_labels,
            &no_datasets,
            &label_settings,
            &run_settings,
        )
        .unwrap_err()
        .code(),
        "dataset_unknown"
    );
}

#[test]
fn validate_refuses_navigation_hooks_whose_labels_all_force_non_navigating_tiers() {
    let (declared_labels, label_settings, datasets, run_settings) = validation_fixture();
    let check = |hooks: &[CrawlHookDeclaration]| {
        super::validate(
            hooks,
            &declared_labels,
            &datasets,
            &label_settings,
            &run_settings,
        )
    };

    assert_eq!(
        check(&[hook(
            "nav_http",
            CrawlHookStage::BeforeNavigation,
            Some(&["http_only"]),
        )])
        .unwrap_err()
        .code(),
        "hook_ineffective"
    );
    check(&[hook(
        "nav_mixed",
        CrawlHookStage::BeforeNavigation,
        Some(&["http_only", "browser_ok"]),
    )])
    .unwrap();
}
