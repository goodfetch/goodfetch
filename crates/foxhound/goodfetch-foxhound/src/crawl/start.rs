//! Starting a crawl's Run (`crawl.start`, ADR 0093): [`CrawlTarget`] names
//! what [`Foxhound::start_crawl`](crate::Foxhound::start_crawl) accepts
//! (`&`[`Crawl`], [`CrawlDeclaration`] or [`CrawlExtraction`]), and
//! [`StartCrawl`] builds and sends `crawl.start`.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::settings::{RunTimeout, wire_timeout};
use goodfetch_collie_client::{ClientConnection, DispatchEvidence, Error, Limits, StartDispatch};
use goodfetch_protocol::catalog::SettingScope;
use goodfetch_protocol::foxhound::crawl::{
    CODE_FREE_LABEL, CRAWL_START, CrawlExtraction, CrawlStartParams, CrawlStarted,
};
use goodfetch_protocol::foxhound::declaration::CrawlDeclaration;
use goodfetch_protocol::run::{Recording, RunId, Tags};
use goodfetch_protocol::settings::SettingInvalidDetails;

use super::{Crawl, CrawlId, CrawlRun, code_free_params};
use crate::Seed;
use crate::crawl_requests::CrawlRequests;
use crate::settings::Settings;

/// What [`Foxhound::start_crawl`](crate::Foxhound::start_crawl) starts (ADR 0093): a `&`[`Crawl`] the
/// program serves, or a code-free crawl the engine handles itself, a
/// [`CrawlDeclaration`] or a [`CrawlExtraction`], whose seeds name their
/// Labels by name ([`Seed::named`], [`Seed::named_sitemap`]). Only this
/// crate implements it.
pub trait CrawlTarget: target::Parts {}

/// What a crawl's start takes from its [`CrawlTarget`], which only this
/// crate implements.
pub(crate) mod target {
    use goodfetch_collie_client::Error;
    use goodfetch_protocol::foxhound::crawl::CrawlStartParams;

    use super::CrawlId;
    use crate::Seed;

    /// What a crawl's start sends and keeps.
    #[derive(Debug)]
    pub struct Started {
        /// The crawl's number.
        pub(crate) id: CrawlId,
        /// The Labels the crawl declares.
        pub(crate) declared: Vec<String>,
        /// `crawl.start`'s params from the seeds, or why it cannot start.
        pub(crate) params: Result<CrawlStartParams, Error>,
    }

    /// A crawl a start sends.
    pub trait Parts {
        /// What the start of this crawl from `seeds` sends.
        fn parts(self, seeds: Vec<Seed>) -> Started;
    }
}

impl target::Parts for &Crawl<'_> {
    fn parts(self, seeds: Vec<Seed>) -> target::Started {
        target::Started {
            id: self.id,
            declared: self.declared(),
            params: self.start_params(seeds),
        }
    }
}

impl CrawlTarget for &Crawl<'_> {}

impl target::Parts for CrawlDeclaration {
    fn parts(self, seeds: Vec<Seed>) -> target::Started {
        let declared = self.labels.iter().map(|label| label.name.clone()).collect();
        let params = code_free_params(seeds).map(|params| CrawlStartParams {
            declaration: Some(self),
            ..params
        });
        target::Started {
            id: CrawlId::next(),
            declared,
            params,
        }
    }
}

impl CrawlTarget for CrawlDeclaration {}

impl target::Parts for CrawlExtraction {
    fn parts(self, seeds: Vec<Seed>) -> target::Started {
        let params = code_free_params(seeds).map(|params| CrawlStartParams {
            extraction: Some(self),
            ..params
        });
        target::Started {
            id: CrawlId::next(),
            declared: vec![CODE_FREE_LABEL.to_owned()],
            params,
        }
    }
}

impl CrawlTarget for CrawlExtraction {}

/// The start of a crawl's Run (`crawl.start`), which awaiting sends.
/// Nothing is sent until it is awaited.
#[must_use = "a crawl's start is sent only when it is awaited"]
#[derive(Debug)]
pub struct StartCrawl {
    connection: ClientConnection,
    requests: Arc<CrawlRequests>,
    crawl: CrawlId,
    declared: Arc<[String]>,
    /// The start's params, or why the crawl cannot start.
    params: Result<CrawlStartParams, Error>,
    /// The Run's own settings, which its params carry once checked.
    settings: Settings,
    /// How long the Run may last, as its start gives it (ADR 0080).
    timeout: RunTimeout,
    /// How many serving loops serve this crawl's handlers (default 1, ADR 0024).
    workers: usize,
    dispatch: StartDispatch,
}

impl StartCrawl {
    /// The start of `crawl`'s Run from `seeds` on `connection`, whose
    /// Runs share `requests`. A code-free crawl takes a number of its own,
    /// so no [`Crawl`] serves its Run.
    pub(crate) fn new(
        connection: &ClientConnection,
        requests: &Arc<CrawlRequests>,
        crawl: impl CrawlTarget,
        seeds: impl IntoIterator<Item = Seed>,
    ) -> Self {
        Self::from_started(
            connection,
            requests,
            target::Parts::parts(crawl, seeds.into_iter().collect()),
        )
    }

    /// Builds a [`StartCrawl`] from pre-extracted [`target::Started`] parts.
    pub(crate) fn from_started(
        connection: &ClientConnection,
        requests: &Arc<CrawlRequests>,
        started: target::Started,
    ) -> Self {
        let target::Started {
            id,
            declared,
            params,
        } = started;
        Self {
            connection: connection.clone(),
            requests: Arc::clone(requests),
            crawl: id,
            declared: declared.into(),
            params,
            settings: Settings::new(),
            timeout: RunTimeout::Setting,
            workers: 1,
            dispatch: StartDispatch::default(),
        }
    }

    /// Lets the Run outlive the Connection, as
    /// [`HandlerlessStart::detached`](crate::HandlerlessStart::detached)
    /// does: closing or dropping its [`CrawlRun`] then sends no
    /// `run.abort`. Only a code-free crawl started on a Daemon detaches;
    /// any other start fails with `detach_unsupported` (ADR 0102).
    pub fn detached(mut self) -> Self {
        if let Ok(params) = &mut self.params {
            params.detached = true;
        }
        self
    }

    /// Names the Run for good, as [`Start::run_id`](crate::Start::run_id)
    /// does: a start with an existing Run ID resumes the Run if it was
    /// interrupted, or returns it as it ended (ADR 0102).
    pub fn run_id(mut self, run_id: &RunId) -> Self {
        if let Ok(params) = &mut self.params {
            params.run_id = Some(run_id.as_str().to_owned());
        }
        self
    }

    /// Resumes the crawl from the Checkpoint at `path` on the engine's
    /// machine while declaring this crawl's Labels, Datasets and Hooks in
    /// code again (ADRs 0002 and 0104). Requires [`Self::run_id`].
    pub fn checkpoint(mut self, path: impl Into<String>) -> Self {
        if let Ok(params) = &mut self.params {
            params.checkpoint = Some(path.into());
        }
        self
    }

    /// Tags the Run, in place of any tags given before, as
    /// [`Start::tags`](crate::Start::tags) does (ADR 0036).
    pub fn tags(mut self, tags: Tags) -> Self {
        if let Ok(params) = &mut self.params {
            params.tags = tags;
        }
        self
    }

    /// Sets the Run's own `limits`, in place of any given before, as
    /// [`Start::limits`](crate::Start::limits) does: each only lowers what
    /// covers the Run, and a start that names the Run again lowers its
    /// Limits and never raises them (ADRs 0080 and 0102).
    pub fn limits(mut self, limits: Limits) -> Self {
        if let Ok(params) = &mut self.params {
            params.limits = limits.into();
        }
        self
    }

    /// Bounds how long the Run may last, in place of its `timeout.run`
    /// setting, as [`Start::timeout`](crate::Start::timeout) does: sent in
    /// whole milliseconds, rounded up, and bounds a Run it resumes on a fresh
    /// clock (ADRs 0080 and 0102). A zero duration fails the start with
    /// `setting_invalid` before anything is sent.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = RunTimeout::After(timeout);
        self
    }

    /// Lets the Run last as long as it takes, whatever `timeout.run` says,
    /// as [`Start::no_timeout`](crate::Start::no_timeout) does.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = RunTimeout::Unbounded;
        self
    }

    /// Sets the Run's own settings, in place of any given before, as
    /// [`Start::settings`](crate::Start::settings) does: what they leave
    /// out the connection's settings give, and its Labels' own settings
    /// override them for their requests (ADRs 0083 and 0093). A key a
    /// Run's start does not set fails the start with
    /// `setting_not_applicable` before anything is sent.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Sets the Response recording the crawl replays or records (ADR 0105):
    /// an input of the Run, so a start that names the Run again with
    /// another fails with `run_conflict`.
    pub fn recording(mut self, recording: Recording) -> Self {
        if let Ok(params) = &mut self.params {
            params.recording = Some(recording);
        }
        self
    }

    /// Offers this Connection's handler to a live crawl another Connection
    /// started, as each of `workers=N` handler processes does (ADR 0024): the
    /// engine leases the crawl's work items to it as `crawl_request.handle`
    /// requests too, as many at once as `crawl.handler.concurrency` allows on
    /// each Connection. Answers the crawl's Run report once the Run ends;
    /// cancelling the call stops new work items, while those already sent still
    /// expect their answers. A Run this engine does not run as a crawl fails
    /// with `run_not_found`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// Runs `count` serving loops on the Connection's runtime for this crawl
    /// (default 1, ADR 0024), multiplying `crawl.handler.concurrency` by
    /// `count` via `crawl.serve` without requiring an importable module.
    /// `0` fails the start with `setting_invalid` before anything is sent.
    pub fn workers(mut self, count: usize) -> Self {
        self.workers = count;
        self
    }

    /// Suppresses automatic transport replay on reconnect (ADR 0081).
    #[doc(hidden)]
    pub fn no_resend(mut self) -> Self {
        self.dispatch.resend = false;
        self
    }

    /// Bounds the client wait for this start RPC call (#4870).
    #[doc(hidden)]
    pub fn dispatch_timeout(mut self, timeout: Duration) -> Self {
        self.dispatch.timeout = Some(timeout);
        self
    }

    /// Attaches authoritative Connection dispatch evidence updated
    /// synchronously when RPC admission transitions this start to sent.
    #[doc(hidden)]
    pub fn dispatch_evidence(mut self, evidence: DispatchEvidence) -> Self {
        self.dispatch.evidence = Some(evidence);
        self
    }
}

impl IntoFuture for StartCrawl {
    type Output = Result<CrawlRun, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<CrawlRun, Error>> + Send + 'static>>;

    /// Opens the connection's stream of Crawl requests before the start
    /// is sent, so the engine's first request finds it. The start carries
    /// the project file the connection carries (ADR 0083).
    fn into_future(self) -> Self::IntoFuture {
        let Self {
            connection,
            requests,
            crawl,
            declared,
            params,
            settings,
            timeout,
            workers,
            dispatch,
        } = self;
        let started = params.and_then(|mut params| {
            if workers == 0 {
                return Err(Error::setting_invalid(
                    "workers must be 1 or more".to_owned(),
                    &SettingInvalidDetails {
                        fix: Some("Pass 1 or more to `workers()`.".to_owned()),
                        key: "workers".to_owned(),
                        layer: None,
                        reason: "workers must be 1 or more".to_owned(),
                        limit: None,
                    },
                ));
            }
            params.settings = settings.within(SettingScope::Run)?;
            params.timeout = wire_timeout(timeout)?;
            params.project = connection.project().cloned();
            requests.open(&connection)?;
            let detached = params.detached;
            let recording = params.recording.take();
            Ok(connection.start_held_with_recording(
                CRAWL_START.name,
                recording,
                detached,
                dispatch,
                move |recording, recording_bytes| {
                    params.recording = recording;
                    params.recording_bytes = recording_bytes;
                    params
                },
                |started: CrawlStarted| (started.started, started.seeds),
            ))
        });
        Box::pin(async move {
            let (run, seeds) = started?.await?;
            Ok(CrawlRun {
                run,
                connection,
                requests,
                crawl,
                declared,
                seeds: seeds.into(),
                workers,
            })
        })
    }
}
