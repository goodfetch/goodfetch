//! The Page check (spec #577, ticket #710; ADRs 0006, 0079 and 0092;
//! pitfall S10): every page of a Session is judged once its navigation
//! reached its document, whatever its HTTP status, so a login page
//! answering 200 is a lost login rather than a success. A page matching the
//! Session's `session.page_check` login page raises `logged_out`; one
//! matching neither its login page nor, when it gives one, its expected
//! page raises `page_check_failed`; both from the call that waited for the
//! navigation. A Session without a Page check is judged by ADR 0006's
//! built-in detector, and Provenance marks each page it judged as weakly
//! checked. The verdict is an effect of the judgement, not a change of the
//! page's state; the recovery ladder that acts on a login page is a later
//! ticket's (#747).
//!
//! The built-in detector judges a Session only once it holds a login
//! (ADR 0006's owner decision of 2026-11-10, ticket #2447): a Session holds
//! one when it opened from a source that carries one (a Borrowed browser
//! today), or, on a Session the engine launched, from the first document
//! outside a login path that arrives after the program filled a password
//! field. A failed login that returns to a login path gives no login. On a
//! Session that holds a login, the built-in detector reads a login page
//! from two signs: a navigation redirected to a login path (a last path
//! segment such as `login` or `sign-in`), or a page outside a login path
//! showing one password field that takes no new password. Before the
//! Session holds a login, a redirect to a login path answers its response
//! while Provenance still writes `page_weakly_checked` with verdict
//! `login_page`; a navigation sent to a login path itself is the program
//! going to log in, never a lost login.
//!
//! A page reached by anything else, such as a click, a form, a script, a
//! popup's opener or a redirect, is judged the same way by the call that
//! waited for its navigation, or by the page's next call.

mod pool_state;

use std::sync::Arc;
use std::time::Duration;

use self::pool_state::PoolStateDetect;
pub(crate) use self::pool_state::{ObservedPoolState, PoolStateWatch};

use crate::sync::{Ordering, StaticAtomicU8 as AtomicU8};

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Values;
use goodfetch_protocol::page::{
    JudgedBy, LOGGED_OUT, LoggedOutDetails, PAGE_CHECK_FAILED, PageCheckFailedDetails, PageId,
    PageResponse, SessionId,
};
use goodfetch_protocol::settings::page_check::{PageCheck, PageMatch};
use goodfetch_protocol::settings::{
    SESSION_PAGE_CHECK, SETTING_INVALID, SettingInvalidDetails, SettingsLayer,
};
use serde::{Deserialize, Serialize};

use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::cdp::driver::PageDriver;
pub(crate) use crate::navigation_provenance::{
    DeferredOrdinary, NavigationKey, build_weakly_checked_entry,
};
use crate::noindex;
use crate::page_reads::Reads;
use crate::trace;
use crate::url_pattern::UrlPattern;
use crate::wall_state::RefetchEligibility;
use crate::walls::{self, WallObservation, WallPolicy};

/// What the Page check reads of the document, in the guard's world.
const READ: &str = include_str!("recovery/page_check.js");

/// The last path segments the built-in detector reads as a login page's,
/// any extension aside.
const LOGIN_SEGMENTS: [&str; 8] = [
    "login",
    "log-in",
    "log_in",
    "logon",
    "signin",
    "sign-in",
    "sign_in",
    "authenticate",
];

/// One compiled matcher of a Page check: URL patterns compiled once when its
/// Session opens (ADR 0140's C4, #3240), and document matchers kept beside
/// their index in `in_document` for `page_check.js`.
#[derive(Clone, Debug)]
enum CompiledMatch {
    /// Compiled URL glob or regular expression, matched in Rust with zero
    /// per-navigation compilation.
    Url(UrlPattern),
    /// Document matcher (`css`, `xpath`, or `text`) evaluated inside
    /// `page_check.js` at `index` in `Read.found`.
    Document { index: usize, matcher: PageMatch },
}

/// A compiled Page check: illegal states (`off: true` with matchers) are
/// unrepresentable, URL matchers are compiled once, and document matchers are
/// pre-collected for `page_check.js`.
#[derive(Clone, Debug)]
enum CompiledPageCheck {
    /// `{ off: true }`: both the Page check and built-in detector are off.
    Off,
    /// Active Page check with precompiled URL matchers and pre-collected
    /// document matchers in evaluation order.
    Active {
        login_page: Option<CompiledMatch>,
        expected_page: Option<CompiledMatch>,
        in_document: Vec<PageMatch>,
    },
}

impl CompiledPageCheck {
    fn compile(check: &PageCheck) -> Result<Self, CallError> {
        if check.off {
            return Ok(Self::Off);
        }
        let mut in_document = Vec::new();
        let mut compile_one = |matcher: &PageMatch| -> Result<CompiledMatch, CallError> {
            match matcher {
                PageMatch::Glob { pattern } => Ok(CompiledMatch::Url(UrlPattern::glob(pattern)?)),
                PageMatch::Regex { pattern } => Ok(CompiledMatch::Url(UrlPattern::regex(pattern)?)),
                PageMatch::Css { .. } | PageMatch::Xpath { .. } | PageMatch::Text { .. } => {
                    let index = in_document.len();
                    in_document.push(matcher.clone());
                    Ok(CompiledMatch::Document {
                        index,
                        matcher: matcher.clone(),
                    })
                }
            }
        };
        let login_page = check
            .login_page
            .as_ref()
            .map(&mut compile_one)
            .transpose()?;
        let expected_page = check
            .expected_page
            .as_ref()
            .map(&mut compile_one)
            .transpose()?;
        Ok(Self::Active {
            login_page,
            expected_page,
            in_document,
        })
    }
}

/// A Session's compiled Page check, and the settings layer that set it.
#[derive(Clone, Debug)]
pub(crate) struct Declared {
    check: CompiledPageCheck,
    layer: SettingsLayer,
}

impl Declared {
    /// The compiled Page check a Session of `run` with its own settings `own`
    /// declares: its own `session.page_check`, else the Run's, if either is
    /// set. URL matchers compile once here when the Session opens (ADR 0140).
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` when a `glob` or `regex` matcher uses a construct
    /// the URL matcher does not support.
    pub(crate) fn of(run: &RunIdentity, own: &Values) -> Result<Option<Self>, CallError> {
        let Some((value, layer)) = (if let Some(value) = own.get(SESSION_PAGE_CHECK.name) {
            Some((value.clone(), SettingsLayer::Run))
        } else {
            run.settings()
                .and_then(|settings| settings.resolved().effective(&SESSION_PAGE_CHECK))
                .map(|effective| (effective.value.clone(), effective.layer))
        }) else {
            return Ok(None);
        };
        // The setting's shape was checked where it was set.
        let Some(check) = serde_json::from_value::<Option<PageCheck>>(value)
            .ok()
            .flatten()
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            check: CompiledPageCheck::compile(&check)?,
            layer,
        }))
    }

    /// The compiled Page check `check` a crawl request's Label declares, set
    /// with the Run's start (ADR 0093).
    ///
    /// # Errors
    ///
    /// `pattern_unsupported` when a `glob` or `regex` matcher uses a construct
    /// the URL matcher does not support.
    pub(crate) fn label(check: &PageCheck) -> Result<Self, CallError> {
        Ok(Self {
            check: CompiledPageCheck::compile(check)?,
            layer: SettingsLayer::Run,
        })
    }
}

/// Whether a Session holds a login for ADR 0006's built-in detector
/// (ticket #2447), shared by every page of the Session:
/// - `FRESH`: opened with no login source and no login completed yet.
/// - `PASSWORD_FILLED`: the program filled a password field; the next
///   arriving document outside a login path promotes to `HELD`, while a
///   document on a login path (a failed login) resets to `FRESH`.
/// - `HELD`: opened from a source that carries a login (such as a Borrowed
///   browser), or a document outside a login path arrived after filling a
///   password field.
#[derive(Debug, Default)]
pub(crate) struct LoginState(AtomicU8);

impl LoginState {
    const FRESH: u8 = 0;
    const PASSWORD_FILLED: u8 = 1;
    const HELD: u8 = 2;

    /// Marks that the Session opened from a source carrying a login.
    pub(crate) fn mark_held(&self) {
        self.0.store(Self::HELD, Ordering::Release);
    }

    /// Whether the Session currently holds a login.
    pub(crate) fn holds_login(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::HELD
    }

    /// Notes that the program filled a password field in this Session.
    pub(crate) fn note_password_filled(&self) {
        let _ = self.0.compare_exchange(
            Self::FRESH,
            Self::PASSWORD_FILLED,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }

    /// Updates login state when a document at `url` arrives: a document
    /// outside a login path promotes `PASSWORD_FILLED` to `HELD`; a
    /// document on a login path resets `PASSWORD_FILLED` to `FRESH` so a
    /// failed login gives no login. `HELD` stays `HELD`.
    pub(crate) fn note_document(&self, url: &str) {
        let next = if login_path(url) {
            Self::FRESH
        } else {
            Self::HELD
        };
        let _ = self.0.compare_exchange(
            Self::PASSWORD_FILLED,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

/// How a Session's pages are judged.
#[derive(Debug)]
pub(crate) struct Checking {
    /// Its compiled Page check, shared across every page of the Session when
    /// it declares one.
    pub(crate) declared: Option<Arc<Declared>>,
    /// Whether the Session holds a login (ADR 0006's built-in detector).
    pub(crate) login: Arc<LoginState>,
}

/// One judgement: the page, its Session and Run, its Page check if it
/// declares one, and the URL its navigation was sent to, when it named one.
pub(crate) struct Judging<'a> {
    pub(crate) run: &'a BrowserRun,
    pub(crate) session: &'a SessionId,
    pub(crate) page_id: &'a PageId,
    pub(crate) driver: &'a PageDriver,
    pub(crate) owner: &'a crate::page_owner::PageOwner,
    pub(crate) blocks: &'a dyn crate::blocks::BlockClassifier,
    pub(crate) checking: &'a Checking,
    pub(crate) refetch_eligibility: RefetchEligibility,
    pub(crate) requested: Option<&'a str>,
    /// The operation that waited for the judged navigation, which names a
    /// failure to read the document; none for the page's next call, for
    /// which such a failure reads as a document showing nothing.
    pub(crate) operation: Option<&'static str>,
}

/// The operation a read for the page's next call is named by, whose
/// failure no call sees.
const NEXT_CALL: &str = "page";

/// What the document showed the navigation's composed detection read.
#[derive(Default, Deserialize)]
struct Read {
    /// Lowercase Block markers found in the document's serialization.
    #[serde(default)]
    markers: Vec<String>,
    /// Whether each element or text match found anything, in the order
    /// asked; `None` for one the document refused.
    #[serde(default)]
    found: Vec<Option<bool>>,
    /// Whether it shows one password field that takes no new password.
    #[serde(default)]
    password: bool,
    /// The `content` of each of its robots `meta` elements.
    #[serde(default)]
    robots: Vec<String>,
    /// Wall detection result when `wall.domains` covers this Run (ADR 0052).
    #[serde(default)]
    wall: Option<WallObservation>,
    /// Where the Consent prompt runner's first pass stands (`"none"` when no
    /// prompt was found or consent detection was not requested).
    #[serde(default)]
    consent: Option<String>,
    /// The encoding the document was decoded with (`document.characterSet`),
    /// when requested (ADR 0119).
    #[serde(default)]
    encoding: Option<String>,
    /// Inline pool Session cookie/storage observation when requested (#1615).
    #[serde(default)]
    pool_state: Option<ObservedPoolState>,
}

/// How a navigation's composed detection read checks the Consent prompt runner
/// (ADR 0048, ADR 0140's C4): skipped when `consent.handling` is `off` or for
/// unjudged reads; otherwise waits for `consent::begin` to finish `START` on
/// `loader` (when a committed loader is known) before invoking `page_check.js`
/// so `pageCheck` cannot overtake `START` (#4553).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum ConsentCheck<'a> {
    #[default]
    Off,
    On {
        loader: Option<&'a str>,
        wait_limit: Duration,
    },
}

/// What a navigation asks its composed detection read for (ADR 0140's C4):
/// Block markers, Consent first-pass state, and `document.characterSet`
/// alongside the Page check, built-in detector and Wall detection.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DetectionPlan<'a> {
    pub(crate) markers: &'a [&'a str],
    pub(crate) consent: ConsentCheck<'a>,
    pub(crate) read_encoding: bool,
    pub(crate) loader: Option<&'a str>,
    pub(crate) pool_state: PoolStateWatch,
}

/// The result of a navigation's one composed detection read (ADR 0140's C4).
pub(crate) struct NavigationRead {
    read: Read,
    ran: bool,
    loader: String,
    /// Whether this detection plan requested a consent check (`ConsentCheck::On`)
    /// paired with a downstream `consent_verdict` / `flush_deferred_provenance`
    /// consumer. When `false` (`ConsentCheck::Off`), `by_built_in` must never
    /// defer `pending_ordinary` because no verdict consumer will flush it.
    check_consent: bool,
}

impl NavigationRead {
    /// The lowercase Block markers found in the document's serialization.
    pub(crate) fn markers(&self) -> &[String] {
        &self.read.markers
    }

    /// Whether the Consent prompt runner's first pass found a prompt on the
    /// main document.
    pub(crate) fn consent_detected(&self) -> bool {
        self.read
            .consent
            .as_deref()
            .is_some_and(|stands| stands != "none")
    }

    /// Updates the navigation's browser `loaderId` when `reclassify_replaced_document`
    /// advances the judged response to a replacement document load.
    pub(crate) fn set_loader(&mut self, loader: String) {
        self.loader = loader;
    }

    /// Takes the decoded document encoding (`document.characterSet`) read
    /// inside the composed read, if requested and available.
    pub(crate) fn take_encoding(&mut self) -> Option<String> {
        self.read.encoding.take()
    }

    /// Whether `page_check.js` executed for this navigation.
    pub(crate) fn ran(&self) -> bool {
        self.ran
    }

    /// Takes the inline pool Session cookie/storage observation read inside
    /// `page_check.js`, if any (#1615).
    pub(crate) fn take_pool_state(&mut self) -> Option<ObservedPoolState> {
        self.read.pool_state.take()
    }
}

/// Borrowed wall-detection rules serialized directly into `page_check.js`'s
/// argument without building an intermediate `serde_json::Value`.
#[derive(Serialize)]
struct WallRules<'a> {
    paywall_selectors: &'a [String],
    ad_blocker_wall_selectors: &'a [String],
}

/// Borrowed argument serialized directly into `page_check.js` without copying
/// Block markers, Page check matchers, or Wall rules into a `Value`.
#[derive(Serialize)]
struct DetectArgument<'a> {
    markers: &'a [&'a str],
    matches: &'a [PageMatch],
    check_password: bool,
    wall_rules: Option<WallRules<'a>>,
    check_consent: bool,
    read_encoding: bool,
    #[serde(flatten)]
    pool_state: PoolStateDetect,
}

/// Runs a navigation's one composed detection read for `judging` and
/// `response` according to `plan` (ADR 0140's C4): Block markers, Page check
/// matchers (or the built-in detector's password field), robots meta tags,
/// Wall detection, Consent first-pass detection, and `document.characterSet`
/// in a single `Runtime.callFunctionOn` in the guard's world.
///
/// Counts one `Row::NavigationDetectionReads` when at least one detector
/// needs to read the document; counts none when only `read_encoding` or
/// nothing is needed. Keeps the guard world in `judging.owner.worlds()`.
///
/// # Cancel safety
///
/// Cancel safe: it only reads the page.
pub(crate) async fn detect(
    judging: &Judging<'_>,
    response: &PageResponse,
    plan: DetectionPlan<'_>,
) -> Result<NavigationRead, CallError> {
    let (in_document, check_password): (&[PageMatch], bool) = match &judging.checking.declared {
        Some(declared) => match &declared.check {
            CompiledPageCheck::Off => (&[], false),
            CompiledPageCheck::Active { in_document, .. } => (in_document.as_slice(), false),
        },
        None => (
            &[],
            !login_path(&response.url) && judging.checking.login.holds_login(),
        ),
    };
    let needs_wall_read = wall_detection_active(judging.run)
        && (judging.checking.declared.is_some() || !login_path(&response.url));
    let check_consent = matches!(plan.consent, ConsentCheck::On { .. });
    let needs_detection = !plan.markers.is_empty()
        || !in_document.is_empty()
        || check_password
        || needs_wall_read
        || check_consent;
    let loader = plan
        .loader
        .or(match plan.consent {
            ConsentCheck::On { loader, .. } => loader,
            ConsentCheck::Off => None,
        })
        .map_or_else(|| response.request_id.clone(), str::to_owned);
    if !needs_detection && !plan.read_encoding {
        return Ok(NavigationRead {
            read: Read::default(),
            ran: false,
            loader,
            check_consent,
        });
    }
    if let ConsentCheck::On {
        loader: Some(loader),
        wait_limit,
    } = plan.consent
        && !judging
            .owner
            .wait_consent_started(loader, wait_limit, judging.run.identity.clock())
            .await
    {
        tracing::debug!(
            page_id = %judging.page_id.0,
            loader,
            "the Consent prompt runner did not start before the action deadline"
        );
    }
    if needs_detection {
        judging
            .run
            .identity
            .metrics()
            .counted_work()
            .count(Row::NavigationDetectionReads);
    }
    let wall_rules = needs_wall_read.then(|| {
        let walls = &judging.run.walls;
        WallRules {
            paywall_selectors: walls.paywall_selectors(),
            ad_blocker_wall_selectors: walls.ad_blocker_wall_selectors(),
        }
    });
    let argument = DetectArgument {
        markers: plan.markers,
        matches: in_document,
        check_password,
        wall_rules,
        check_consent,
        read_encoding: plan.read_encoding,
        pool_state: plan.pool_state.into(),
    };
    // A navigation's judgement, the Page's own work: no call's read.
    let read = Reads::of(CdpPage::of(judging.driver))
        .in_page_if_readable::<_, Read>(READ, &argument, judging.operation.unwrap_or(NEXT_CALL))
        .await;
    let read = match (read, judging.operation) {
        (Ok(read), _) => read.unwrap_or_default(),
        (Err(failure), Some(_)) => return Err(failure),
        (Err(_), None) => Read::default(),
    };
    Ok(NavigationRead {
        read,
        ran: true,
        loader,
        check_consent,
    })
}

/// Judges the document `response` answered for `judging`'s navigation using
/// the result of [`detect`] already read for this document, making no extra
/// detection read (except reading `robots` meta tags if a URL-only Page check
/// failed when no composed read had run).
///
/// # Cancel safety
///
/// Dropping the future may lose a Provenance entry.
pub(crate) async fn judge_with_read(
    judging: &Judging<'_>,
    response: &PageResponse,
    detected: NavigationRead,
) -> Result<(), CallError> {
    let verdict = match &judging.checking.declared {
        Some(declared) => match &declared.check {
            CompiledPageCheck::Off => {
                if let Some(wall) = detected.read.wall.as_ref() {
                    observe_detected_wall(judging, response, wall).await;
                }
                Ok(())
            }
            CompiledPageCheck::Active {
                login_page,
                expected_page,
                ..
            } => {
                by_page_check(
                    judging,
                    ActivePageCheck {
                        login_page: login_page.as_ref(),
                        expected_page: expected_page.as_ref(),
                        layer: declared.layer,
                    },
                    response,
                    detected,
                )
                .await
            }
        },
        None => by_built_in(judging, response, detected).await,
    };
    judging.checking.login.note_document(&response.url);
    verdict
}

/// Active precompiled Page check matchers and owning layer for [`by_page_check`].
struct ActivePageCheck<'a> {
    login_page: Option<&'a CompiledMatch>,
    expected_page: Option<&'a CompiledMatch>,
    layer: SettingsLayer,
}

/// The verdict of the Session's own precompiled Page check (zero glob or
/// regex compilations per navigation, ADR 0140's C4).
async fn by_page_check(
    judging: &Judging<'_>,
    check: ActivePageCheck<'_>,
    response: &PageResponse,
    detected: NavigationRead,
) -> Result<(), CallError> {
    let ActivePageCheck {
        login_page,
        expected_page,
        layer,
    } = check;
    let matches = |matcher: &CompiledMatch| -> Result<bool, CallError> {
        match matcher {
            CompiledMatch::Url(pattern) => Ok(pattern.matches(&response.url)),
            CompiledMatch::Document { index, matcher } => {
                match detected.read.found.get(*index).copied() {
                    Some(Some(found)) => Ok(found),
                    Some(None) => Err(refused(matcher, layer)),
                    None => Ok(false),
                }
            }
        }
    };
    let login = login_page.map(matches).transpose()?;
    if login == Some(true) {
        stop_refetch_if_cleared(judging, response, "login_page").await;
        return Err(logged_out(response, JudgedBy::PageCheck));
    }
    let expected = expected_page.map(matches).transpose()?;
    if expected == Some(false) {
        let robots = if detected.ran {
            detected.read.robots
        } else {
            self::read_robots(judging).await?
        };
        return Err(CallError::new(
            &PAGE_CHECK_FAILED,
            format!(
                "The page `{}`, answered with {}, is neither the expected page nor the login page of its Session's Page check: check where the program navigated, or widen `{}`'s `expected_page`.",
                response.url, response.status, SESSION_PAGE_CHECK.name
            ),
            &PageCheckFailedDetails {
                url: response.url.clone(),
                status: response.status,
                noindex: noindex::marked(&response.headers, &robots),
            },
        ));
    }
    if let Some(wall) = detected.read.wall.as_ref() {
        observe_detected_wall(judging, response, wall).await;
    }
    Ok(())
}

/// The verdict of the built-in detector, which Provenance marks as a weak
/// check.
async fn by_built_in(
    judging: &Judging<'_>,
    response: &PageResponse,
    detected: NavigationRead,
) -> Result<(), CallError> {
    let holds_login = judging.checking.login.holds_login();
    let login = if login_path(&response.url) {
        judging
            .requested
            .is_some_and(|requested| is_login_redirect(requested, &response.url))
    } else {
        holds_login && detected.ran && detected.read.password
    };
    let consent_detected = detected.check_consent
        && (detected.consent_detected() || judging.owner.has_pending_consent());
    let key = NavigationKey::new(judging.page_id.clone(), detected.loader);
    let deferred = DeferredOrdinary {
        session_id: judging.session.0.clone(),
        url: response.url.clone(),
        verdict: if login { "login_page" } else { "passed" },
    };
    if consent_detected && !(login && holds_login) {
        judging
            .run
            .navigation_provenance
            .defer_ordinary(&key, deferred);
    } else if let Some(site_prefs) = judging.run.navigation_provenance.claim_ordinary(&key) {
        trace::counted_provenance_with(judging.run, Row::NavigationProvenanceEntries, || {
            build_weakly_checked_entry(&key, &deferred, site_prefs.as_ref())
        })
        .await;
    }
    if login {
        stop_refetch_if_cleared(judging, response, "login_page").await;
    }
    if login && holds_login {
        return Err(logged_out(response, JudgedBy::BuiltIn));
    }
    if !login_path(&response.url)
        && let Some(wall) = detected.read.wall.as_ref()
    {
        observe_detected_wall(judging, response, wall).await;
    }
    Ok(())
}

/// Flushes any deferred built-in detector ordinary C4 Provenance entry once
/// the Consent prompt runner's verdict has settled (ADR 0140 Q4): emits the
/// ordinary `page_weakly_checked` entry ONLY if no passive consent observation
/// already claimed the navigation's single ordinary slot.
pub(crate) async fn flush_deferred_provenance(
    run: &BrowserRun,
    page_id: &PageId,
    loader: Option<&str>,
) {
    if let Some(loader) = loader {
        let key = NavigationKey::new(page_id.clone(), loader);
        if let Some((deferred, site_prefs)) =
            run.navigation_provenance.flush_deferred_ordinary(&key)
        {
            trace::counted_provenance_with(run, Row::NavigationProvenanceEntries, || {
                build_weakly_checked_entry(&key, &deferred, site_prefs.as_ref())
            })
            .await;
        }
        if let Some(flushed) = run.navigation_provenance.flush_pending_failed(&key) {
            trace::counted_provenance_with(run, Row::NavigationProvenanceEntries, || {
                crate::navigation_provenance::build_flushed_failed_consent_entry(&key, &flushed)
            })
            .await;
        }
        return;
    }
    for (key, deferred, site_prefs) in run.navigation_provenance.flush_deferred_for_page(page_id) {
        trace::counted_provenance_with(run, Row::NavigationProvenanceEntries, || {
            build_weakly_checked_entry(&key, &deferred, site_prefs.as_ref())
        })
        .await;
    }
    for (key, flushed) in run
        .navigation_provenance
        .flush_pending_failed_for_page(page_id)
    {
        trace::counted_provenance_with(run, Row::NavigationProvenanceEntries, || {
            crate::navigation_provenance::build_flushed_failed_consent_entry(&key, &flushed)
        })
        .await;
    }
}

pub(crate) use crate::navigation_provenance::PrunedPageProvenance;

/// Writes any pending deferred ordinary or witnessed-failed Provenance entries
/// drained from [`NavigationProvenance::drain_and_prune_page`] to `run.trace`,
/// doing zero work when `pruned` is empty (ADR 0140 Q4 & E5).
pub(crate) async fn emit_pruned_page_provenance(run: &BrowserRun, pruned: PrunedPageProvenance) {
    for (key, deferred, site_prefs) in pruned.ordinary {
        trace::counted_provenance_with(run, Row::NavigationProvenanceEntries, || {
            build_weakly_checked_entry(&key, &deferred, site_prefs.as_ref())
        })
        .await;
    }
    for (key, flushed) in pruned.failed {
        trace::counted_provenance_with(run, Row::NavigationProvenanceEntries, || {
            crate::navigation_provenance::build_flushed_failed_consent_entry(&key, &flushed)
        })
        .await;
    }
}

/// Atomically drains pending Provenance entries, removes `page_id`'s records,
/// tombstones `page_id`, and writes any drained entries to `run.trace`.
pub(crate) async fn flush_and_prune_page_provenance(run: &BrowserRun, page_id: &PageId) {
    let pruned = run.navigation_provenance.drain_and_prune_page(page_id);
    if !pruned.is_empty() {
        emit_pruned_page_provenance(run, pruned).await;
    }
}

/// Dispatches a Wall detected during Page check or built-in detection into
/// `walls::handle_detected_wall` without duplicating the wiring.
async fn observe_detected_wall(
    judging: &Judging<'_>,
    response: &PageResponse,
    wall: &WallObservation,
) {
    let ctx = walls::WallContext {
        run: judging.run,
        session: judging.session,
        page_id: judging.page_id,
        driver: judging.driver,
        owner: judging.owner,
        blocks: judging.blocks,
    };
    let work = judging.run.identity.metrics().counted_work();
    walls::handle_detected_wall(
        &ctx,
        response,
        wall,
        judging.refetch_eligibility,
        |reloaded| async move {
            is_login_page_for_refetch(judging.driver, &reloaded, &response.url, work).await
        },
    )
    .await;
}

/// Ends Wall refetching for `response`'s domain when this Session previously
/// cleared site data for that domain and later hit a login page (ADR 0052).
async fn stop_refetch_if_cleared(judging: &Judging<'_>, response: &PageResponse, cause: &str) {
    let Some(domain) = crate::interception::domain_key(&response.url) else {
        return;
    };
    if judging.run.walls.session_cleared(judging.session, &domain)
        && !judging.run.walls.is_stopped(&domain)
    {
        walls::record_refetch_stop(
            judging.run,
            judging.session,
            judging.page_id,
            &response.url,
            &domain,
            cause,
        )
        .await;
    }
}

/// Checks whether a document returned by a Wall refetch is a login page
/// (either a redirect to a login path or a document carrying a login password
/// input), without triggering lost-login recovery (ADR 0052:91-92).
pub(crate) async fn is_login_page_for_refetch(
    driver: &PageDriver,
    response: &PageResponse,
    original_url: &str,
    work: &goodfetch_counted_work::CountedWork,
) -> bool {
    if is_login_redirect(original_url, &response.url) {
        return true;
    }
    work.count(Row::NavigationDetectionReads);
    let argument = DetectArgument {
        markers: &[],
        matches: &[],
        check_password: true,
        wall_rules: None,
        check_consent: false,
        read_encoding: false,
        pool_state: PoolStateDetect::default(),
    };
    let Ok(Some(read)) = Reads::of(CdpPage::of(driver))
        .in_page_if_readable::<_, Read>(READ, &argument, "wall.refetch_login_check")
        .await
    else {
        return false;
    };
    read.password
}

fn wall_detection_active(run: &BrowserRun) -> bool {
    run.identity
        .settings()
        .is_some_and(|settings| WallPolicy::of(settings.resolved()).needs_detection())
}

/// Reads only the document's robots `meta` tags when a URL-only Page check
/// failed and no composed detection read had run for this document.
async fn read_robots(judging: &Judging<'_>) -> Result<Vec<String>, CallError> {
    judging
        .run
        .identity
        .metrics()
        .counted_work()
        .count(Row::NavigationDetectionReads);
    let argument = DetectArgument {
        markers: &[],
        matches: &[],
        check_password: false,
        wall_rules: None,
        check_consent: false,
        read_encoding: false,
        pool_state: PoolStateDetect::default(),
    };
    let read = Reads::of(CdpPage::of(judging.driver))
        .in_page_if_readable::<_, Read>(READ, &argument, judging.operation.unwrap_or(NEXT_CALL))
        .await;
    let read = match (read, judging.operation) {
        (Ok(read), _) => read.unwrap_or_default(),
        (Err(failure), Some(_)) => return Err(failure),
        (Err(_), None) => Read::default(),
    };
    Ok(read.robots)
}

/// `logged_out` for the login page `response` answered, judged by `by`.
fn logged_out(response: &PageResponse, by: JudgedBy) -> CallError {
    logged_out_with_ladder(&response.url, response.status, by, Vec::new(), None, 0)
}

/// `logged_out` after the recovery ladder finished without restoring the
/// login (ADRs 0006 and 0092; ticket #747).
pub(crate) fn logged_out_with_ladder(
    url: &str,
    status: u16,
    by: JudgedBy,
    steps: Vec<goodfetch_protocol::page::recovery::RecoveryStepRecord>,
    login_error: Option<String>,
    recoveries: u32,
) -> CallError {
    let judged = match by {
        JudgedBy::PageCheck => format!("its Session's Page check, `{}`", SESSION_PAGE_CHECK.name),
        JudgedBy::BuiltIn => {
            "the built-in detector, since the Session declares no Page check".to_owned()
        }
    };
    let summary = if steps.is_empty() {
        String::new()
    } else {
        let listed: Vec<String> = steps
            .iter()
            .map(|step| format!("{}: {}", step.step.as_str(), step.reason))
            .collect();
        format!(" Recovery steps: {}.", listed.join("; "))
    };
    CallError::new(
        &LOGGED_OUT,
        format!(
            "The page `{url}`, answered with {status}, is a login page, judged by {judged}: the Session's login is lost.{summary} Log in again on this page, or open the Session from a source that holds the login."
        ),
        &LoggedOutDetails {
            url: url.to_owned(),
            status,
            judged_by: by,
            steps,
            login_error,
            recoveries,
        },
    )
}

/// `setting_invalid` for `matcher`, a selector or an expression the
/// document refused, set in `layer`.
fn refused(matcher: &PageMatch, layer: SettingsLayer) -> CallError {
    let reason = format!(
        "the page match {} is no selector or expression a document takes",
        serde_json::to_string(matcher).unwrap_or_default()
    );
    CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is invalid in {}: {reason}.",
            SESSION_PAGE_CHECK.name,
            layer.as_str()
        ),
        &SettingInvalidDetails {
            key: SESSION_PAGE_CHECK.name.to_owned(),
            layer: Some(layer),
            reason,
            limit: None,
            fix: None,
        },
    )
}

/// Whether a navigation requested for `requested` and arriving at `reached`
/// redirected onto a login path, per ADR 0006's built-in login detector.
#[must_use]
pub fn is_login_redirect(requested: &str, reached: &str) -> bool {
    login_path(reached) && !same_document(requested, reached)
}

/// Whether `url`'s last path segment, any extension aside, is a login page's
/// (ADR 0006).
pub fn is_login_path(url: &str) -> bool {
    login_path(url)
}

/// Whether `url`'s last path segment, any extension aside, is a login
/// page's.
fn login_path(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let last = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let stem = last.split('.').next().unwrap_or_default();
    LOGIN_SEGMENTS
        .iter()
        .any(|segment| stem.eq_ignore_ascii_case(segment))
}

/// Whether `requested` and `reached` name one document, their fragments
/// aside.
fn same_document(requested: &str, reached: &str) -> bool {
    match (url::Url::parse(requested), url::Url::parse(reached)) {
        (Ok(mut requested), Ok(mut reached)) => {
            requested.set_fragment(None);
            reached.set_fragment(None);
            requested == reached
        }
        _ => requested == reached,
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::page::PATTERN_UNSUPPORTED;
    use goodfetch_protocol::settings::page_check::{PageCheck, PageMatch};

    use super::{CompiledMatch, CompiledPageCheck, LoginState};

    #[test]
    fn compiled_page_check_compiles_url_patterns_and_indexes_document_matchers() {
        let off = CompiledPageCheck::compile(&PageCheck {
            off: true,
            ..PageCheck::default()
        })
        .expect("off page check compiles");
        assert!(matches!(off, CompiledPageCheck::Off));

        let active = CompiledPageCheck::compile(&PageCheck {
            login_page: Some(PageMatch::Glob {
                pattern: "**/login".to_owned(),
            }),
            expected_page: Some(PageMatch::Css {
                selector: "main".to_owned(),
            }),
            off: false,
        })
        .expect("glob + css page check compiles");
        let CompiledPageCheck::Active {
            login_page: Some(CompiledMatch::Url(login)),
            expected_page: Some(CompiledMatch::Document { index, matcher }),
            in_document,
        } = active
        else {
            panic!("expected compiled url login_page and indexed css expected_page");
        };
        assert!(login.matches("https://app.test/login"));
        assert!(!login.matches("https://app.test/home"));
        assert_eq!(index, 0);
        assert_eq!(in_document, vec![matcher]);
    }

    #[test]
    fn compiled_page_check_refuses_unsupported_url_patterns_at_compile_time() {
        let bad_regex = CompiledPageCheck::compile(&PageCheck {
            login_page: Some(PageMatch::Regex {
                pattern: "a(?=b)".to_owned(),
            }),
            expected_page: None,
            off: false,
        })
        .expect_err("lookaround regex must fail when compiled");
        assert_eq!(bad_regex.code(), PATTERN_UNSUPPORTED.name);

        let bad_glob = CompiledPageCheck::compile(&PageCheck {
            login_page: None,
            expected_page: Some(PageMatch::Glob {
                pattern: "**/{a,{b}}".to_owned(),
            }),
            off: false,
        })
        .expect_err("nested glob braces must fail when compiled");
        assert_eq!(bad_glob.code(), PATTERN_UNSUPPORTED.name);
    }

    #[test]
    fn a_fresh_session_holds_a_login_only_after_a_password_fill_reaches_a_non_login_path() {
        let state = LoginState::default();
        assert!(!state.holds_login());

        state.note_document("https://example.test/reports");
        assert!(!state.holds_login());

        state.note_password_filled();
        state.note_document("https://example.test/login");
        assert!(!state.holds_login());

        state.note_document("https://example.test/reports");
        assert!(!state.holds_login());

        state.note_password_filled();
        state.note_document("https://example.test/reports");
        assert!(state.holds_login());

        state.note_document("https://example.test/login");
        assert!(state.holds_login());
    }

    #[test]
    fn a_source_marked_held_holds_a_login_from_the_start() {
        let state = LoginState::default();
        state.mark_held();
        assert!(state.holds_login());

        state.note_password_filled();
        state.note_document("https://example.test/login");
        assert!(state.holds_login());
    }
}
