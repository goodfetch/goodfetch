use std::collections::BTreeSet;

use goodfetch_engine::secrets;
use goodfetch_protocol::catalog::{OperationKind, Product};
use goodfetch_protocol::entries::operations_of;
use goodfetch_protocol::secret_reference::Provider;

use super::composition;

#[test]
fn collies_composition_has_exactly_one_handler_for_each_operation_of_collies_catalog() {
    let mut handled: Vec<&str> = composition().operations().collect();
    // A read sends no message, so the engine has no handler for it (issue
    // 2798).
    let mut catalog: Vec<&str> = operations_of(Product::Collie)
        .filter(|op| op.kind != OperationKind::Read)
        .map(|op| op.name)
        .collect();

    handled.sort_unstable();
    catalog.sort_unstable();
    assert_eq!(handled, catalog);
}

/// ADR 0015's list of V1 providers, every scheme a Secret reference names,
/// against those Collie's engine registers: what it carries and what its
/// composition builds for each Run. Only the caller's (#652) and a Secret
/// provider Plugin's (area 7) come from elsewhere; a scheme missing from
/// both fails here.
/// Covers: story:4-50
#[test]
fn collies_engine_registers_a_provider_for_each_scheme_of_adr_0015s_list() {
    let elsewhere = [Provider::Caller, Provider::Plugin];
    let registered: BTreeSet<Provider> = secrets::CARRIED
        .into_iter()
        .chain(
            composition()
                .secret_providers()
                .into_iter()
                .map(|(provider, _)| provider),
        )
        .collect();

    let missing: Vec<&str> = Provider::ALL
        .into_iter()
        .filter(|provider| !elsewhere.contains(provider) && !registered.contains(provider))
        .map(Provider::as_str)
        .collect();

    assert_eq!(missing, Vec::<&str>::new());
}

#[test]
fn collies_composition_includes_document_convert() {
    assert!(
        composition()
            .operations()
            .any(|operation| operation == "document.convert"),
        "Collie composition must register document.convert"
    );
}

#[cfg(feature = "executable")]
#[rstest::rstest]
#[case::multi_session_no_raw_cdp(false, false)]
#[case::single_session_with_raw_cdp(true, true)]
fn browser_host_composition_excludes_document_convert(
    #[case] single_session: bool,
    #[case] allow_raw_cdp: bool,
) {
    assert!(
        !super::browser_host_composition(single_session, allow_raw_cdp)
            .operations()
            .any(|operation| operation == "document.convert"),
        "Browser host composition (single_session={single_session}, allow_raw_cdp={allow_raw_cdp}) must exclude document.convert (ADR 0096)"
    );
}

#[test]
fn linked_composition_omits_goodfetch_live_view() {
    assert!(
        !composition()
            .contributions()
            .any(|name| name == "goodfetch-live-view"),
        "linked SDK composition must not take goodfetch-live-view (ADR 0130)"
    );
}

#[cfg(feature = "executable")]
#[test]
fn executable_composition_includes_goodfetch_live_view() {
    assert!(
        super::executable_composition()
            .contributions()
            .any(|name| name == "goodfetch-live-view"),
        "Collie executable composition must include goodfetch-live-view (ADR 0130)"
    );
}
