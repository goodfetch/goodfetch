//! `resolve` as a table over Access modes, Session sources and browser
//! families: each case gives a Session's own settings, its Run's and its
//! user configuration's, and the plan or the refusal it opens with.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_engine::request_signing::SignatureProfile;
use goodfetch_engine::settings::{Layers, Resolved, Values, resolve as resolve_settings};
use goodfetch_identity_profile::{EngineFamily, IdentitySeed};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::session_source::SessionSource;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{
    AccessMode, BrowserFamily, ChromiumBuild, FingerprintMethod, HOST_OS, MethodSource, Refusal,
    RuntimeDomain, SessionIdentityPlan, SessionSettings, SigningPlan, StealthProfile, Unbuilt,
    resolve,
};

/// The values `settings` sets in `layer`.
fn values(layer: SettingsLayer, settings: &Value) -> Values {
    let nested: Map<String, Value> = serde_json::from_value(settings.clone()).expect("an object");
    Values::read(layer, &nested, Product::Collie).expect("the settings read")
}

/// A Run's resolved settings, from its user configuration and its own.
fn run(user: &Value, run: &Value) -> Resolved {
    let layers = Layers {
        user_configuration: values(SettingsLayer::UserConfiguration, user),
        run: values(SettingsLayer::Run, run),
        ..Layers::default()
    };
    resolve_settings(&layers, Product::Collie, Product::Collie).expect("the Run's settings resolve")
}

fn source(value: &Value) -> SessionSource {
    serde_json::from_value(value.clone()).expect("a Session source")
}

fn standard(layer: SettingsLayer) -> SessionIdentityPlan {
    SessionIdentityPlan {
        mode: AccessMode::Standard,
        layer,
        profile: None,
        signing: None,
    }
}

/// An `identified` plan chosen in `layer`, signing with `env:BOT_KEY`, set
/// in `key_layer`, for the directory at `https://bot.example` under `profile`.
fn identified_with(
    layer: SettingsLayer,
    key_layer: SettingsLayer,
    profile: SignatureProfile,
) -> SessionIdentityPlan {
    SessionIdentityPlan {
        mode: AccessMode::Identified,
        layer,
        profile: None,
        signing: Some(SigningPlan {
            key: SecretReference::parse("env:BOT_KEY").expect("a Secret reference"),
            layer: key_layer,
            agent: "https://bot.example".to_owned(),
            profile,
        }),
    }
}

/// An `identified` plan chosen in `layer`, signing with `env:BOT_KEY`, set
/// in `key_layer`, for the directory at `https://bot.example`.
fn identified(layer: SettingsLayer, key_layer: SettingsLayer) -> SessionIdentityPlan {
    identified_with(layer, key_layer, SignatureProfile::Cloudflare)
}

/// A `stealth` plan chosen in `layer`: `stealth`'s defaults, as `set`
/// changes them; its Fingerprint method, left unset, falls back to `basic`.
fn stealth(layer: SettingsLayer, set: impl FnOnce(&mut StealthProfile)) -> SessionIdentityPlan {
    let mut profile = StealthProfile {
        family: EngineFamily::Chromium,
        fingerprint_method: FingerprintMethod::Basic,
        method_source: MethodSource::FellBack,
        generated_identity: true,
        os: Vec::new(),
        device: Vec::new(),
        brand: Vec::new(),
        human_input: true,
        chromium_build: ChromiumBuild::Goodfetch,
        headless: false,
        runtime: RuntimeDomain::Refused,
    };
    set(&mut profile);
    SessionIdentityPlan {
        mode: AccessMode::Stealth,
        layer,
        profile: Some(profile),
        signing: None,
    }
}

fn defaults(_: &mut StealthProfile) {}

/// A profile whose Fingerprint method was set to `method` in the Run.
fn chosen(method: FingerprintMethod) -> impl FnOnce(&mut StealthProfile) {
    move |profile| {
        profile.fingerprint_method = method;
        profile.method_source = MethodSource::Set(RUN);
    }
}

/// A profile `set` changes, whose identity is drawn from Firefox's
/// population.
fn on_firefox(set: impl FnOnce(&mut StealthProfile)) -> impl FnOnce(&mut StealthProfile) {
    move |profile| {
        set(profile);
        profile.family = EngineFamily::Firefox;
    }
}

const RUN: SettingsLayer = SettingsLayer::Run;
const USER: SettingsLayer = SettingsLayer::UserConfiguration;
const NOTHING: Value = Value::Null;

/// Covers: story:8-2, story:8-3, story:8-4, story:8-5, story:8-6, story:8-9, story:8-10, story:8-102
/// Covers: setting:browser.access_mode, setting:stealth.fingerprint_method, setting:stealth.generated_identity, setting:browser.headless_shell
/// Covers: setting:stealth.identity.os, setting:stealth.identity.device, setting:stealth.identity.brand
/// Covers: setting:stealth.human_input, setting:stealth.chromium_build, setting:stealth.allow_runtime
/// Covers: setting:identified.signing_key, setting:identified.signature_agent, setting:identified.signature_profile
#[rstest]
// Modes, on a fresh Session of the Chromium family.
#[case::nothing_set_is_standard(json!({}), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
#[case::identified_from_the_run(json!({}), json!({ "browser": { "access_mode": "identified" }, "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(identified(RUN, RUN)))]
#[case::stealth_takes_its_defaults(json!({}), json!({ "browser": { "access_mode": "stealth" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(stealth(RUN, defaults)))]
#[case::stealth_keeps_the_items_set(
    json!({ "browser": { "access_mode": "stealth" }, "stealth": { "human_input": false, "identity": { "os": ["windows"], "device": ["desktop"] } } }),
    json!({ "browser": { "headless": true }, "stealth": { "chromium_build": "clearcote" } }),
    json!({}),
    NOTHING,
    BrowserFamily::Chromium,
    Ok(stealth(RUN, |profile| {
        profile.human_input = false;
        profile.os = vec!["windows".to_owned()];
        profile.device = vec!["desktop".to_owned()];
        profile.headless = true;
        profile.chromium_build = ChromiumBuild::Clearcote;
    }))
)]
#[case::stealth_allowing_the_runtime_domain(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "allow_runtime": true } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Ok(stealth(RUN, |profile| profile.runtime = RuntimeDomain::Allowed)))]
#[case::stealth_with_its_fingerprint_switched_off(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "fingerprint_method": "none" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Ok(stealth(RUN, chosen(FingerprintMethod::None))))]
#[case::a_fingerprint_method_makes_it_stealth(json!({ "stealth": { "fingerprint_method": "basic" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Ok(stealth(RUN, chosen(FingerprintMethod::Basic))))]
#[case::an_inherited_fingerprint_method_makes_it_stealth(
    json!({}),
    json!({ "stealth": { "fingerprint_method": "js_injection", "generated_identity": false } }),
    json!({}),
    NOTHING,
    BrowserFamily::Chromium,
    Ok(stealth(RUN, |profile| {
        chosen(FingerprintMethod::JsInjection)(profile);
        profile.generated_identity = false;
    }))
)]
#[case::a_closer_fingerprint_method_overrules_an_inherited_mode(json!({ "stealth": { "fingerprint_method": "engine" } }), json!({ "browser": { "access_mode": "standard" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(stealth(RUN, chosen(FingerprintMethod::Engine))))]
#[case::a_closer_mode_overrules_an_inherited_fingerprint_method(json!({ "browser": { "access_mode": "identified" } }), json!({ "stealth": { "fingerprint_method": "engine" } }), json!({ "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), NOTHING, BrowserFamily::Chromium, Ok(identified(RUN, USER)))]
#[case::an_explicit_standard_beside_a_fingerprint_method(json!({ "browser": { "access_mode": "standard" }, "stealth": { "fingerprint_method": "basic" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::ModeBesideMethod { mode: AccessMode::Standard, layer: RUN }))]
#[case::an_identified_beside_a_fingerprint_method_in_one_layer(json!({}), json!({}), json!({ "browser": { "access_mode": "identified" }, "stealth": { "fingerprint_method": "engine" } }), NOTHING, BrowserFamily::Chromium, Err(Refusal::ModeBesideMethod { mode: AccessMode::Identified, layer: USER }))]
// Stealth items under `standard` and `identified`.
#[case::a_stealth_item_set_on_a_standard_session(json!({ "stealth": { "human_input": true } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::ItemOnStandard { key: "stealth.human_input" }))]
#[case::the_runtime_domain_allowed_on_a_standard_session(json!({ "stealth": { "allow_runtime": true } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::ItemOnStandard { key: "stealth.allow_runtime" }))]
#[case::no_fingerprint_set_on_a_standard_session(json!({ "stealth": { "fingerprint_method": "none" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::ItemOnStandard { key: "stealth.fingerprint_method" }))]
#[case::an_inherited_stealth_item_yields_to_standard(json!({}), json!({ "stealth": { "human_input": true, "identity": { "brand": ["chrome"] } } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
#[case::a_masking_item_set_on_an_identified_session(json!({ "stealth": { "generated_identity": true } }), json!({ "browser": { "access_mode": "identified" } }), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::MaskingOnIdentified { key: "stealth.generated_identity" }))]
#[case::an_inherited_masking_item_yields_to_identified(json!({ "browser": { "access_mode": "identified" } }), json!({ "stealth": { "human_input": true, "chromium_build": "clearcote" }, "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(identified(RUN, RUN)))]
// What an `identified` Session signs with.
#[case::identified_signs_with_its_own_key(json!({ "browser": { "access_mode": "identified" }, "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Ok(identified(RUN, RUN)))]
#[case::identified_with_ietf_01_profile(json!({ "browser": { "access_mode": "identified" }, "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example", "signature_profile": "ietf_01" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Ok(identified_with(RUN, RUN, SignatureProfile::Ietf01)))]
#[case::identified_inherits_ietf_01_profile_from_run(json!({}), json!({ "browser": { "access_mode": "identified" }, "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example", "signature_profile": "ietf_01" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(identified_with(RUN, RUN, SignatureProfile::Ietf01)))]
#[case::signature_profile_set_on_a_standard_session(json!({ "identified": { "signature_profile": "ietf_01" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::SigningNotIdentified { key: "identified.signature_profile", mode: AccessMode::Standard }))]
#[case::signature_profile_set_on_a_stealth_session(json!({ "browser": { "access_mode": "stealth" }, "identified": { "signature_profile": "ietf_01" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::SigningNotIdentified { key: "identified.signature_profile", mode: AccessMode::Stealth }))]
#[case::signature_profile_set_on_a_borrowed_browser(json!({ "identified": { "signature_profile": "ietf_01" } }), json!({}), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Err(Refusal::OnBorrowed { key: "identified.signature_profile", source: "cdp_url" }))]
#[case::inherited_signature_profile_yields_to_standard(json!({}), json!({ "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example", "signature_profile": "ietf_01" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
#[case::identified_without_a_key(json!({ "browser": { "access_mode": "identified" }, "identified": { "signature_agent": "https://bot.example" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::UnsignedIdentified { key: "identified.signing_key", layer: RUN }))]
#[case::identified_without_an_agent(json!({}), json!({}), json!({ "browser": { "access_mode": "identified" }, "identified": { "signing_key": "env:BOT_KEY" } }), NOTHING, BrowserFamily::Chromium, Err(Refusal::UnsignedIdentified { key: "identified.signature_agent", layer: USER }))]
#[case::a_masking_item_is_refused_before_a_missing_key(json!({ "browser": { "access_mode": "identified" }, "stealth": { "human_input": true } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::MaskingOnIdentified { key: "stealth.human_input" }))]
#[case::a_signing_item_set_on_a_standard_session(json!({ "identified": { "signing_key": "env:BOT_KEY" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::SigningNotIdentified { key: "identified.signing_key", mode: AccessMode::Standard }))]
#[case::a_signing_item_set_on_a_stealth_session(json!({ "browser": { "access_mode": "stealth" }, "identified": { "signature_agent": "https://bot.example" } }), json!({}), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::SigningNotIdentified { key: "identified.signature_agent", mode: AccessMode::Stealth }))]
#[case::inherited_signing_items_yield_to_standard(json!({}), json!({ "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
// Sources.
#[case::stealth_on_a_saved_identity(json!({ "browser": { "access_mode": "stealth" } }), json!({}), json!({}), json!({ "kind": "saved_identity", "name": "shop" }), BrowserFamily::Chromium, Ok(stealth(RUN, defaults)))]
#[case::identified_on_a_saved_identity(json!({ "browser": { "access_mode": "identified" } }), json!({ "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), json!({}), json!({ "kind": "saved_identity", "name": "shop" }), BrowserFamily::Chromium, Ok(identified(RUN, RUN)))]
#[case::identified_at_a_state_file_import(json!({ "browser": { "access_mode": "identified" } }), json!({}), json!({}), json!({ "kind": "state_file", "path": "state.json" }), BrowserFamily::Chromium, Err(Refusal::IdentifiedAt { layer: RUN, source: "state_file" }))]
#[case::identified_at_a_cookie_header_import(json!({}), json!({}), json!({ "browser": { "access_mode": "identified" } }), json!({ "kind": "cookie_header", "header": "a=b", "domain": "example.com" }), BrowserFamily::Chromium, Err(Refusal::IdentifiedAt { layer: USER, source: "cookie_header" }))]
#[case::identified_at_an_installed_browser_import(json!({}), json!({ "browser": { "access_mode": "identified" } }), json!({}), json!({ "kind": "installed_browser", "browser": "edge", "domains": ["example.com"] }), BrowserFamily::Chromium, Err(Refusal::IdentifiedAt { layer: RUN, source: "installed_browser" }))]
#[case::identified_on_a_profile_directory(json!({ "browser": { "access_mode": "identified" } }), json!({}), json!({}), json!({ "kind": "profile_directory", "path": "/profile", "browser": "chrome", "domains": ["example.com"] }), BrowserFamily::Chromium, Err(Refusal::IdentifiedAt { layer: RUN, source: "profile_directory" }))]
#[case::stealth_at_an_import(json!({ "browser": { "access_mode": "stealth" } }), json!({}), json!({}), json!({ "kind": "state_file", "path": "state.json" }), BrowserFamily::Chromium, Ok(stealth(RUN, defaults)))]
#[case::stealth_on_a_firefox_profile_directory(json!({ "stealth": { "fingerprint_method": "engine" } }), json!({}), json!({}), json!({ "kind": "profile_directory", "path": "/profile", "browser": "firefox", "domains": ["example.com"] }), BrowserFamily::Firefox, Ok(stealth(RUN, on_firefox(chosen(FingerprintMethod::Engine)))))]
#[case::stealth_on_webkit(json!({ "browser": { "access_mode": "stealth" } }), json!({}), json!({}), json!({ "kind": "installed_browser", "browser": "safari", "domains": ["example.com"] }), BrowserFamily::WebKit, Err(Refusal::StealthOnWebKit { layer: RUN }))]
#[case::an_inherited_fingerprint_method_on_webkit(json!({}), json!({}), json!({ "stealth": { "fingerprint_method": "basic" } }), json!({ "kind": "profile_directory", "path": "/profile", "browser": "safari", "domains": ["example.com"] }), BrowserFamily::WebKit, Err(Refusal::StealthOnWebKit { layer: USER }))]
#[case::standard_on_webkit(json!({}), json!({}), json!({}), json!({ "kind": "installed_browser", "browser": "safari", "domains": ["example.com"] }), BrowserFamily::WebKit, Ok(standard(SettingsLayer::Default)))]
// A Borrowed browser stays `standard`.
#[case::stealth_set_where_a_borrowed_browser_opens(json!({ "browser": { "access_mode": "stealth" } }), json!({}), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Err(Refusal::OnBorrowed { key: "browser.access_mode", source: "cdp_url" }))]
#[case::identified_set_where_a_borrowed_browser_opens(json!({ "browser": { "access_mode": "identified" } }), json!({}), json!({}), json!({ "kind": "running_browser", "browser": "chrome", "domains": ["example.com"] }), BrowserFamily::Chromium, Err(Refusal::OnBorrowed { key: "browser.access_mode", source: "running_browser" }))]
#[case::a_fingerprint_method_set_where_a_borrowed_browser_opens(json!({ "stealth": { "fingerprint_method": "engine" } }), json!({}), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Err(Refusal::OnBorrowed { key: "stealth.fingerprint_method", source: "cdp_url" }))]
#[case::an_inherited_stealth_yields_to_a_borrowed_browser(json!({}), json!({ "browser": { "access_mode": "stealth" }, "stealth": { "human_input": true } }), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
#[case::a_signing_item_set_where_a_borrowed_browser_opens(json!({ "identified": { "signing_key": "env:BOT_KEY" } }), json!({}), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Err(Refusal::OnBorrowed { key: "identified.signing_key", source: "cdp_url" }))]
#[case::standard_set_where_a_borrowed_browser_opens(json!({ "browser": { "access_mode": "standard" } }), json!({}), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
// The headless shell (#3224) runs only headless, and never under `stealth`.
#[case::the_headless_shell_opens_standard(json!({}), json!({ "browser": { "headless_shell": true } }), json!({}), NOTHING, BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
#[case::the_headless_shell_beside_a_headful_browser(json!({}), json!({ "browser": { "headless_shell": true, "headless": false } }), json!({}), NOTHING, BrowserFamily::Chromium, Err(Refusal::ShellNotHeadless { layer: RUN }))]
#[case::a_configured_headless_shell_beside_a_headful_run(json!({}), json!({ "browser": { "headless": false } }), json!({ "browser": { "headless_shell": true } }), NOTHING, BrowserFamily::Chromium, Err(Refusal::ShellNotHeadless { layer: USER }))]
#[case::a_configured_headless_shell_under_stealth(json!({ "browser": { "access_mode": "stealth" } }), json!({}), json!({ "browser": { "headless_shell": true } }), NOTHING, BrowserFamily::Chromium, Err(Refusal::ShellUnderStealth { layer: USER }))]
#[case::the_headless_shell_yields_to_a_borrowed_browser(json!({}), json!({ "browser": { "headless_shell": true, "headless": false } }), json!({}), json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium, Ok(standard(SettingsLayer::Default)))]
fn a_session_opens_in_the_access_mode_its_settings_and_source_resolve_to(
    #[case] own: Value,
    #[case] run_settings: Value,
    #[case] user: Value,
    #[case] source_value: Value,
    #[case] family: BrowserFamily,
    #[case] expected: Result<SessionIdentityPlan, Refusal>,
) {
    let own = values(SettingsLayer::Run, &own);
    let resolved = run(&user, &run_settings);
    let opened_from = (!source_value.is_null()).then(|| source(&source_value));
    let settings = SessionSettings::new(&own, Some(&resolved));

    assert_eq!(resolve(&settings, opened_from.as_ref(), family), expected);
}

/// A Session on a Run started without settings opens `standard`, and its
/// own settings still choose its mode.
#[test]
fn a_run_without_settings_leaves_the_session_its_own() {
    let nothing = Values::default();
    let own = values(
        SettingsLayer::Run,
        &json!({ "stealth": { "fingerprint_method": "basic" } }),
    );

    assert_eq!(
        resolve(
            &SessionSettings::new(&nothing, None),
            None,
            BrowserFamily::Chromium
        ),
        Ok(standard(SettingsLayer::Default))
    );
    assert_eq!(
        resolve(
            &SessionSettings::new(&own, None),
            None,
            BrowserFamily::Chromium
        ),
        Ok(stealth(RUN, chosen(FingerprintMethod::Basic)))
    );
}

/// A Session runs on its source's browser family: Chromium for a fresh one
/// and for a file, Firefox's and `WebKit`'s for theirs.
#[rstest]
#[case::fresh(NOTHING, BrowserFamily::Chromium)]
#[case::a_state_file(json!({ "kind": "state_file", "path": "state.json" }), BrowserFamily::Chromium)]
#[case::a_brave_profile(json!({ "kind": "profile_directory", "path": "/p", "browser": "brave", "domains": [] }), BrowserFamily::Chromium)]
#[case::a_firefox_profile(json!({ "kind": "profile_directory", "path": "/p", "browser": "firefox", "domains": [] }), BrowserFamily::Firefox)]
#[case::an_installed_safari(json!({ "kind": "installed_browser", "browser": "safari", "domains": [] }), BrowserFamily::WebKit)]
#[case::a_running_firefox(json!({ "kind": "running_browser", "browser": "firefox", "domains": [] }), BrowserFamily::Firefox)]
#[case::a_cdp_url(json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }), BrowserFamily::Chromium)]
fn a_session_runs_on_its_sources_browser_family(
    #[case] source_value: Value,
    #[case] expected: BrowserFamily,
) {
    let opened_from = (!source_value.is_null()).then(|| source(&source_value));

    assert_eq!(BrowserFamily::of(opened_from.as_ref()), expected);
}

/// A `standard` and an `identified` Session open, and so does a `stealth`
/// one, but for the effects this engine does not build yet, each refused
/// with `capability_unavailable` (ADR 0083) in the layer that set it, or
/// the default's when `stealth` turns it on: the `engine` Fingerprint
/// method and a chosen Chromium build. A generated identity, human-like
/// input, what it is drawn from and the headful browser `stealth` defaults
/// to open.
///
/// Covers: setting:stealth.fingerprint_method, setting:stealth.generated_identity, setting:stealth.human_input, setting:stealth.identity.os, setting:stealth.chromium_build
#[rstest]
#[case::standard(json!({}), json!({}), json!({}), Ok(()))]
#[case::identified(json!({}), json!({}), json!({ "browser": { "access_mode": "identified" }, "identified": { "signing_key": "env:BOT_KEY", "signature_agent": "https://bot.example" } }), Ok(()))]
#[case::stealth_without_what_is_unbuilt(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "generated_identity": false, "human_input": false } }), json!({ "browser": { "headless": true } }), json!({}), Ok(()))]
#[case::stealth_with_a_method_set(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "fingerprint_method": "js_injection","generated_identity": false, "human_input": false } }), json!({ "browser": { "headless": false } }), json!({}), Ok(()))]
#[case::the_engine_method(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "fingerprint_method": "engine", "generated_identity": false, "human_input": false } }), json!({ "browser": { "headless": true } }), json!({}), Err(Refusal::EngineUnavailable { layer: RUN }))]
#[case::the_engine_method_configured(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "generated_identity": false, "human_input": false } }), json!({ "browser": { "headless": true } }), json!({ "stealth": { "fingerprint_method": "engine" } }), Err(Refusal::EngineUnavailable { layer: USER }))]
#[case::a_generated_identity_by_default(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "human_input": false } }), json!({ "browser": { "headless": true } }), json!({}), Ok(()))]
#[case::human_input_configured(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "generated_identity": false } }), json!({ "browser": { "headless": true } }), json!({ "stealth": { "human_input": true } }), Ok(()))]
#[case::human_input_by_default(json!({ "browser": { "access_mode": "stealth" } }), json!({ "browser": { "headless": true } }), json!({}), Ok(()))]
#[case::what_an_identity_is_drawn_from(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "fingerprint_method": "basic", "human_input": false, "identity": { "os": ["windows", "macos", "linux"], "device": ["desktop"], "brand": ["edge"] } } }), json!({ "browser": { "headless": true } }), json!({}), Ok(()))]
#[case::a_chromium_build_configured(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "generated_identity": false, "human_input": false } }), json!({ "browser": { "headless": true } }), json!({ "stealth": { "chromium_build": "clearcote" } }), Err(Refusal::UnbuiltItem { key: "stealth.chromium_build", layer: USER, item: Unbuilt::Set }))]
#[case::a_headful_browser_by_default(json!({ "browser": { "access_mode": "stealth" }, "stealth": { "generated_identity": false, "human_input": false } }), json!({}), json!({}), Ok(()))]
fn only_what_this_engine_builds_opens(
    #[case] own: Value,
    #[case] run_settings: Value,
    #[case] user: Value,
    #[case] expected: Result<(), Refusal>,
) {
    let own = values(SettingsLayer::Run, &own);
    let resolved = run(&user, &run_settings);
    let settings = SessionSettings::new(&own, Some(&resolved));
    let plan = resolve(&settings, None, BrowserFamily::Chromium).expect("the Session's plan");

    assert_eq!(plan.built(&settings).map(|_| ()), expected);
}

/// A `stealth` Session whose identity values its browser family's
/// population draws no browser from does not open: it is refused at the
/// setting that names a value outside the population, or that empties it,
/// in the layer that set it.
///
/// Covers: story:8-38, setting:stealth.identity.os, setting:stealth.identity.device, setting:stealth.identity.brand
#[rstest]
#[case::an_os_outside_the_population(json!({ "os": ["ios"] }), json!({}), BrowserFamily::Chromium, "stealth.identity.os", RUN)]
#[case::a_configured_brand_firefox_has_not(json!({}), json!({ "stealth": { "identity": { "brand": ["edge"] } } }), BrowserFamily::Firefox, "stealth.identity.brand", USER)]
#[case::a_device_no_browser_of_the_os_has(json!({ "os": ["macos"], "device": ["mobile"] }), json!({}), BrowserFamily::Chromium, "stealth.identity.device", RUN)]
fn an_identity_outside_the_population_is_refused(
    #[case] identity: Value,
    #[case] user: Value,
    #[case] family: BrowserFamily,
    #[case] key: &str,
    #[case] layer: SettingsLayer,
) {
    let own = values(
        SettingsLayer::Run,
        &json!({ "browser": { "access_mode": "stealth" }, "stealth": { "fingerprint_method": "basic", "identity": identity } }),
    );
    let resolved = run(&user, &json!({}));
    let settings = SessionSettings::new(&own, Some(&resolved));

    let error = resolve(&settings, None, family)
        .expect("the Session resolves")
        .narrowing()
        .expect("its identity is narrowed")
        .identity(IdentitySeed(0))
        .expect_err("the population draws nothing from it");

    let refusal = Refusal::outside_population(&settings, &error);
    assert!(
        matches!(&refusal, Refusal::IdentityOutsidePopulation { key: refused, layer: at, reason }
            if *refused == key && *at == layer && !reason.is_empty()),
        "{refusal:?}"
    );
}

/// A `stealth` Session draws its Identity profile from what its
/// `stealth.identity.*` values narrow the population to, and draws none
/// with `stealth.generated_identity` off, its values checked all the same.
/// Under `basic`, set or fallen back to, it keeps the machine's operating
/// system (#599's Q5 and its re-cut of #997), so it is refused a
/// `stealth.identity.os` that leaves it out and a device the machine is
/// not.
///
/// Covers: story:8-36, setting:stealth.generated_identity, setting:stealth.identity.os, setting:stealth.identity.device
#[rstest]
#[case::the_os_set(json!({ "fingerprint_method": "basic", "identity": { "os": ["android", HOST_OS] } }), Ok(Some(HOST_OS)))]
#[case::the_fallback(json!({}), Ok(Some(HOST_OS)))]
#[case::the_fallback_among_the_os_set(json!({ "identity": { "os": ["android", HOST_OS] } }), Ok(Some(HOST_OS)))]
#[case::no_generated_identity(json!({ "generated_identity": false, "identity": { "os": ["windows"] } }), Ok(None))]
#[case::the_fallback_outside_the_os_set(json!({ "identity": { "os": ["android"] } }), Err("stealth.identity.os"))]
#[case::the_method_set_outside_the_os_set(json!({ "fingerprint_method": "basic", "identity": { "os": ["android"] } }), Err("stealth.identity.os"))]
#[case::a_device_the_machine_is_not(json!({ "fingerprint_method": "basic", "identity": { "device": ["mobile"] } }), Err("stealth.identity.device"))]
#[case::no_generated_identity_outside_the_population(json!({ "generated_identity": false, "identity": { "os": ["ios"] } }), Err("stealth.identity.os"))]
fn a_stealth_session_draws_its_identity_from_its_narrowing(
    #[case] mut stealth: Value,
    #[case] expected: Result<Option<&str>, &str>,
) {
    // Human-like input is orthogonal to identity narrowing; disable it here.
    stealth["human_input"] = json!(false);
    let own = values(
        SettingsLayer::Run,
        &json!({ "browser": { "access_mode": "stealth", "headless": true }, "stealth": stealth }),
    );
    let settings = SessionSettings::new(&own, None);

    let drawn = resolve(&settings, None, BrowserFamily::Chromium)
        .expect("the Session resolves")
        .built(&settings)
        .and_then(|plan| {
            plan.narrowing()
                .map(|narrowing| narrowing.identity(IdentitySeed(3)))
                .transpose()
                .map(Option::flatten)
                .map_err(|error| Refusal::outside_population(&settings, &error))
        })
        .map(|identity| identity.map(|identity| identity.os.as_str()));

    match (drawn, expected) {
        (Ok(os), Ok(expected)) => assert_eq!(os, expected),
        (Err(Refusal::IdentityOutsidePopulation { key, layer, .. }), Err(expected)) => {
            assert_eq!((key, layer), (expected, RUN));
        }
        (drawn, expected) => panic!("{drawn:?} where {expected:?} was expected"),
    }
}

/// `browser.access_mode: identified` with an identity-carrying entry in
/// `session.pool.sources` (`cookie_header`) refuses with `setting_not_applicable`
/// at Run start, while a Borrowed browser entry (`cdp_url`) stays `standard`
/// and returns `Ok(None)`.
///
/// Covers: story:6-252, story:6-254
#[test]
fn run_signing_plan_for_sources_refuses_identity_sources_and_clears_borrowed_browsers() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let resolved = run(
        &json!({}),
        &json!({
            "browser": { "access_mode": "identified" },
            "identified": {
                "signing_key": "env:GOODFETCH_TEST_KEY",
                "signature_agent": "https://agent.example/.well-known/http-message-signatures-directory"
            }
        }),
    );

    let cookie = SessionSource::CookieHeader {
        header: "session=abc".to_owned(),
        domain: "example.com".to_owned(),
    };
    let refused = super::resolve_signing_plan_for_sources(&resolved, &[cookie])
        .expect_err("identified access_mode must refuse identity-carrying session.pool.sources");
    assert!(
        matches!(
            refused,
            Refusal::IdentifiedAt { source, .. } if source == "cookie_header"
        ),
        "{refused:?}"
    );

    let cdp = SessionSource::CdpUrl {
        url: "ws://127.0.0.1:9222/devtools/browser/1".to_owned(),
        headers: None,
        exclusive: None,
        domains: Some(vec!["example.com".to_owned()]),
    };
    let borrowed = super::resolve_signing_plan_for_sources(&resolved, &[cdp])
        .expect("borrowed browser in session.pool.sources stays standard");
    assert!(borrowed.is_none(), "{borrowed:?}");
}
