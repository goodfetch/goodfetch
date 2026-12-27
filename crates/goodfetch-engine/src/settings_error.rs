//! Pure translation of [`SettingsError`] into protocol [`CallError`] and
//! connection surface [`RunOrigin`] mapping (ADRs 0083, 0096 and 0099).

use goodfetch_protocol::checkpoint::{FORMAT_VERSION_UNSUPPORTED, FormatVersionUnsupportedDetails};
use goodfetch_protocol::connection::{NOT_IN_PRODUCT, Surface};
use goodfetch_protocol::formats::Compatibility;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, RunOrigin, SETTING_INVALID,
    SETTING_LOCKED, SETTING_NOT_APPLICABLE, SETTING_UNKNOWN, SettingInvalidDetails,
    SettingLockedDetails, SettingNotApplicableDetails, SettingUnknownDetails, SettingsLayer,
};

use crate::call_error::{CallError, named};
use crate::composition::CallContext;
use crate::product::{Identity, Requested};
use crate::settings::{self, RunRecipe, SettingsError};

/// The failure a call on `context`'s Connection answers with for a refused
/// setting: the one translation of each refusal into its Error code. A
/// setting the engine's Product lacks is worded for Goodfetch Cloud's
/// gateway when the Connection's `hello` came from it, naming the run's
/// Product rather than an install that would not help there (ADR 0096).
pub fn settings_error(error: &SettingsError, context: &CallContext) -> CallError {
    translated(error, context.identity(), context.behind_gateway())
}

/// The failure a call on `context`'s Connection answers with for a refused
/// setting during a Recipe's run (ADR 0096): a `not_in_product` refusal whose
/// needed Product is outside `recipe`'s declared Product names the Recipe and
/// tells the author to name that Product in the manifest (adding the install
/// command only on a local engine that lacks it). A Recipe that names Foxhound
/// on a local Collie engine keeps ADR 0087's `fix`.
pub fn settings_error_for_recipe(
    error: &SettingsError,
    recipe: Option<&RunRecipe>,
    context: &CallContext,
) -> CallError {
    if let (SettingsError::NotInProduct { key, needs }, Some(recipe)) = (error, recipe)
        && !recipe.product.contains(*needs)
    {
        let (message, details) = context.identity().not_in_product_for_recipe(
            &recipe.name,
            recipe.product,
            key,
            *needs,
            context.behind_gateway(),
        );
        return CallError::new(&NOT_IN_PRODUCT, message, &details);
    }
    settings_error(error, context)
}

/// The failure a command of the executable itself answers with for a
/// refused setting, outside any Connection: no gateway relays it, so a
/// setting the engine's Product lacks names the install that carries it.
pub fn local_settings_error(error: &SettingsError, identity: &Identity) -> CallError {
    translated(error, identity, false)
}

/// `setting_invalid` for the setting `key`, set in `layer`, that lists
/// `domain` in its `domains`, below its `registrable` domain, which the
/// `fix` gives instead.
pub fn below_registrable(
    message: String,
    (key, layer): (&str, Option<SettingsLayer>),
    domain: &str,
    registrable: &str,
) -> CallError {
    CallError::new(
        &SETTING_INVALID,
        message,
        &SettingInvalidDetails {
            key: key.to_owned(),
            layer,
            reason: settings::not_registrable(domain, registrable),
            limit: None,
            fix: Some(format!("Give `{registrable}` in `domains`")),
        },
    )
}

/// `capability_unavailable` for the setting `key`, set in `layer`, whose
/// `feature` the engine does not build yet, with its default as the `fix`.
fn unbuilt(
    message: String,
    (key, layer): (&str, SettingsLayer),
    feature: &str,
    fix: &str,
) -> CallError {
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        message,
        &CapabilityUnavailableDetails {
            key: key.to_owned(),
            layer,
            kind: feature.to_owned(),
            fix: fix.to_owned(),
        },
    )
}

/// `error`'s message with the setting keys the Client set marked, which the
/// Client reads in its own form (ADR 0099): the key refused at the Run's
/// layer where the message first names it, and the closest one an unknown
/// key gets. A key read from a file or the environment reads as written
/// there, canonically, as does a key a `fix` names in a file to edit, and
/// one the catalog lacks, as a Client may write one, as written.
fn keys_marked(error: &SettingsError) -> String {
    let message = error.to_string();
    let (layer, keys) = match error {
        SettingsError::Unknown {
            key,
            layer,
            closest,
        } => (*layer, [Some(key.as_str()), closest.as_deref()]),
        SettingsError::Invalid { key, layer, .. }
        | SettingsError::NotRegistrable { key, layer, .. } => (*layer, [Some(key.as_str()), None]),
        SettingsError::NotApplicable { key, layer, .. }
        | SettingsError::Locked { key, layer, .. }
        | SettingsError::Unavailable { key, layer, .. } => {
            (Some(*layer), [Some(key.as_str()), None])
        }
        SettingsError::NotInProduct { .. }
        | SettingsError::HookDuplicate { .. }
        | SettingsError::Format { .. }
        | SettingsError::OlderMajorPolicy { .. } => (None, [None, None]),
    };
    if layer != Some(SettingsLayer::Run) {
        return message;
    }
    keys.into_iter()
        .flatten()
        .filter(|key| settings::setting(key).is_some())
        .fold(message, |message, key| {
            message.replacen(
                &format!("`{key}`"),
                &format!("`{}`", named::setting(key)),
                1,
            )
        })
}

/// [`settings_error`]'s translation, for the engine `identity` names,
/// behind Goodfetch Cloud's gateway or not: the setting its message names,
/// and the closest one an unknown key gets, in its Client's form (ADR 0099).
pub(crate) fn translated(
    error: &SettingsError,
    identity: &Identity,
    behind_gateway: bool,
) -> CallError {
    let message = keys_marked(error);
    match error {
        SettingsError::Unknown {
            key,
            layer,
            closest,
        } => CallError::new(
            &SETTING_UNKNOWN,
            message,
            &SettingUnknownDetails {
                key: key.clone(),
                layer: *layer,
                closest: closest.clone(),
            },
        ),
        SettingsError::Invalid { key, layer, reason } => CallError::new(
            &SETTING_INVALID,
            message,
            &SettingInvalidDetails {
                key: key.clone(),
                layer: *layer,
                reason: reason.clone(),
                limit: None,
                fix: None,
            },
        ),
        SettingsError::NotRegistrable {
            key,
            layer,
            domain,
            registrable,
        } => below_registrable(message, (key, *layer), domain, registrable),
        SettingsError::NotApplicable { key, layer, fix } => CallError::new(
            &SETTING_NOT_APPLICABLE,
            message,
            &SettingNotApplicableDetails {
                key: key.clone(),
                layer: *layer,
                fix: fix.clone(),
            },
        ),
        SettingsError::Locked {
            key,
            layer,
            limit,
            fix,
        } => CallError::new(
            &SETTING_LOCKED,
            message,
            &SettingLockedDetails {
                key: key.clone(),
                layer: *layer,
                limit: limit.clone(),
                fix: fix.clone(),
            },
        ),
        SettingsError::Unavailable {
            key,
            layer,
            feature,
            fix,
        } => unbuilt(message, (key, *layer), feature, fix),
        SettingsError::NotInProduct { key, needs } => {
            let (message, details) =
                identity.not_in_product(Requested::Name(key), *needs, behind_gateway);
            CallError::new(&NOT_IN_PRODUCT, message, &details)
        }
        SettingsError::HookDuplicate { hook, stage } => CallError::new(
            &goodfetch_protocol::hook::HOOK_DUPLICATE,
            message,
            &goodfetch_protocol::hook::HookDuplicateDetails {
                hook: hook.clone(),
                stage: stage.clone(),
            },
        ),
        SettingsError::Format {
            format,
            found,
            supported,
            install,
            ..
        } => format_unsupported(error, message, format, found, supported, install.as_deref()),
        SettingsError::OlderMajorPolicy { major, current, .. } => CallError::new(
            &FORMAT_VERSION_UNSUPPORTED,
            message,
            &FormatVersionUnsupportedDetails {
                format: goodfetch_protocol::formats::OPERATOR_POLICY.name.to_owned(),
                found: major.clone(),
                supported: current.clone(),
                fix: "Run `upgrade-files` with this Goodfetch, then try again.".to_owned(),
            },
        ),
    }
}

fn format_unsupported(
    error: &SettingsError,
    message: String,
    format: &'static str,
    found: &str,
    supported: &str,
    install: Option<&str>,
) -> CallError {
    CallError::new(
        &FORMAT_VERSION_UNSUPPORTED,
        message,
        &FormatVersionUnsupportedDetails {
            format: format.to_owned(),
            found: found.to_owned(),
            supported: supported.to_owned(),
            fix: format_fix(error, install, format, found),
        },
    )
}

/// What a settings file of the `format` version `found`, which `error`
/// refuses, asks of its user: the Product version to `install`, the upgrade
/// of an older major's file, or a Goodfetch that reads it.
fn format_fix(error: &SettingsError, install: Option<&str>, format: &str, found: &str) -> String {
    match install {
        Some(install) => format!("Install Goodfetch {install} or newer, then try again."),
        None if error_is_older_major(error) => "Run `upgrade-files`, then try again.".to_owned(),
        None => format!("Upgrade Goodfetch to a version that reads {format} {found}."),
    }
}

fn error_is_older_major(error: &SettingsError) -> bool {
    matches!(
        error,
        SettingsError::Format {
            compatibility: Compatibility::OlderMajor,
            ..
        }
    )
}

/// Where run-layer values from `surface` come from (ADR 0083; issue 1403):
/// an Integration reaching the HTTP listener supplies values from its form;
/// every other surface supplies values from its `settings` option.
pub(crate) fn run_origin(surface: Surface) -> RunOrigin {
    match surface {
        Surface::HttpListener => RunOrigin::Form,
        Surface::SdkTypescript
        | Surface::SdkPython
        | Surface::Rust
        | Surface::Cli
        | Surface::Mcp
        | Surface::Kennel
        | Surface::Cloud
        | Surface::BrowserHost
        | Surface::Worker => RunOrigin::Settings,
    }
}
