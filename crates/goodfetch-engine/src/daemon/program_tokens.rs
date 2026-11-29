//! Program tokens declared in configuration as Secret references
//! (`daemon.program_tokens`, ADR 0049; ticket #669): resolved through the
//! engine's Secret driver, masked in all outputs, verified in constant time,
//! and reloaded whenever user configuration or Operator policy changes on disk
//! so removing a declaration revokes the token immediately.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_protocol::daemon::PROGRAM_TOKENS;
use goodfetch_protocol::home::{OPERATOR_POLICY_FILE, USER_CONFIGURATION_FILE};
use goodfetch_protocol::secret_reference::SecretReference;
use secrecy::{ExposeSecret as _, SecretString};

use crate::endpoint::same_token;
use crate::engine_context::EngineContext;
use crate::mask::{Mask, Reach};
use crate::secrets::Purpose;
use crate::sync::{AsyncMutex, Mutex};
use crate::tasks::TaskOwner;

/// Metadata fingerprint of one settings file so unchanged files avoid
/// re-reading configuration on every `hello` (ADR 0140).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    length: u64,
    #[cfg(unix)]
    inode: u64,
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads file metadata on the tasks module's blocking policy"
)]
fn stamp_of(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt as _;
        meta.ino()
    };
    Some(FileStamp {
        modified: meta.modified().ok(),
        length: meta.len(),
        #[cfg(unix)]
        inode,
    })
}

/// Live cache of resolved `daemon.program_tokens` for an Exposed Daemon.
#[derive(Clone)]
pub(crate) struct ProgramTokens {
    inner: Arc<Inner>,
}

struct Inner {
    files: [PathBuf; 2],
    engine: EngineContext,
    blocking: TaskOwner,
    mask: Mask,
    reloading: AsyncMutex<()>,
    state: Mutex<State>,
}

struct State {
    stamps: Option<[Option<FileStamp>; 2]>,
    tokens: Vec<SecretString>,
}

impl ProgramTokens {
    /// Creates a live program-token verifier watching the machine's Operator
    /// policy and user configuration files under `per_major`.
    pub(crate) fn new(
        per_major: &Path,
        engine: EngineContext,
        blocking: TaskOwner,
        mask: Mask,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                files: [
                    per_major.join(OPERATOR_POLICY_FILE),
                    per_major.join(USER_CONFIGURATION_FILE),
                ],
                engine,
                blocking,
                mask,
                reloading: AsyncMutex::new(()),
                state: Mutex::new(State {
                    stamps: None,
                    tokens: Vec::new(),
                }),
            }),
        }
    }

    async fn current_stamps(&self) -> [Option<FileStamp>; 2] {
        let files = self.inner.files.clone();
        self.inner
            .blocking
            .blocking(move || [stamp_of(&files[0]), stamp_of(&files[1])])
            .await
    }

    /// Checks whether `candidate` matches any currently configured
    /// `daemon.program_tokens` entry in constant time, reloading configuration
    /// first if either machine settings file changed on disk.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future aborts any in-flight reload without corrupting the
    /// previously cached tokens.
    pub(crate) async fn authenticates(&self, candidate: &str) -> bool {
        let current_stamps = self.current_stamps().await;

        let needs_reload = {
            let guard = self.inner.state.lock();
            guard.stamps != Some(current_stamps)
        };
        if needs_reload {
            let _reloading = self.inner.reloading.lock().await;
            let fresh_stamps = self.current_stamps().await;
            let still_needs_reload = {
                let guard = self.inner.state.lock();
                guard.stamps != Some(fresh_stamps)
            };
            if still_needs_reload {
                let reloaded = self.reload().await;
                let mut guard = self.inner.state.lock();
                guard.tokens = reloaded;
                guard.stamps = Some(fresh_stamps);
            }
        }
        let guard = self.inner.state.lock();
        guard
            .tokens
            .iter()
            .any(|expected| same_token(candidate, expected.expose_secret()))
    }

    async fn reload(&self) -> Vec<SecretString> {
        self.inner.engine.settings().refresh().await;
        let snapshot = self.inner.engine.settings().snapshot().await;
        let Ok(resolved) = snapshot.resolved() else {
            return Vec::new();
        };
        let Some(entries) = resolved.value(&PROGRAM_TOKENS).as_array() else {
            return Vec::new();
        };
        if entries.is_empty() {
            return Vec::new();
        }
        let layer = resolved
            .effective(&PROGRAM_TOKENS)
            .map(|effective| effective.layer);
        let Some(run_secrets) = self.inner.engine.secret_driver().machine_secrets(resolved) else {
            return Vec::new();
        };
        let mut tokens = Vec::with_capacity(entries.len());
        for item in entries {
            let Some(text) = item.as_str() else {
                continue;
            };
            let Ok(reference) = SecretReference::parse(text) else {
                continue;
            };
            let purpose = Purpose {
                placeholder: PROGRAM_TOKENS.name,
                domain: None,
                domains: &[],
                layer,
                run_id: None,
            };
            match run_secrets.resolve(&reference, &purpose).await {
                Ok(secret) => {
                    self.inner
                        .mask
                        .join(PROGRAM_TOKENS.name, &secret, Reach::Value);
                    tokens.push(secret);
                }
                Err(error) => {
                    tracing::warn!(
                        reference = %reference,
                        %error,
                        "a `daemon.program_tokens` Secret reference could not be resolved"
                    );
                }
            }
        }
        tokens
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests run on the test Clock/Entropy and write temporary settings files"
)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::home::USER_CONFIGURATION_FILE;
    use goodfetch_protocol::secret_reference::{Provider, SecretReference};
    use goodfetch_test_support::{TestEnv, runtime};
    use secrecy::SecretString;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::Notify;

    use super::ProgramTokens;
    use crate::call_error::CallError;
    use crate::clock::Clock;
    use crate::composition::{CallContext, Composition, Contribution, Handler};
    use crate::engine::{Dependencies, Engine};
    use crate::entropy::Entropy;
    use crate::home::{Home, RunStateLocation};
    use crate::mask::{Masks, Redaction};
    use crate::product::{Channel, Identity};
    use crate::run_state::RunStateOptions;
    use crate::secrets::{ConfigProblem, Keychain, ProviderFailure, Resolving, SecretProvider};
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use crate::transport::{self, Network};

    const TOKEN_V1: &str = "fake-program-token-v1-0001";
    const TOKEN_V2: &str = "fake-program-token-v2-0002";

    const RACE_OP: Operation = Operation {
        name: "test.program_tokens_race",
        description: "Drives concurrent ProgramTokens::authenticates across a config update.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    struct GatedProvider {
        v1_started: Arc<Notify>,
        release_v1: Arc<Notify>,
        v1_resolves: Arc<AtomicUsize>,
        v2_resolves: Arc<AtomicUsize>,
    }

    impl SecretProvider for GatedProvider {
        fn resolve<'a>(&'a self, reference: &'a SecretReference) -> Resolving<'a> {
            let text = reference.as_str().to_owned();
            Box::pin(async move {
                match text.as_str() {
                    "op://vault/t1/tok" => {
                        self.v1_resolves.fetch_add(1, Ordering::SeqCst);
                        self.v1_started.notify_one();
                        self.release_v1.notified().await;
                        Ok(SecretString::from(TOKEN_V1.to_owned()))
                    }
                    "op://vault/t2/tok" => {
                        self.v2_resolves.fetch_add(1, Ordering::SeqCst);
                        Ok(SecretString::from(TOKEN_V2.to_owned()))
                    }
                    _ => Err(ProviderFailure::Missing),
                }
            })
        }

        fn check_config(&self) -> Result<(), ConfigProblem> {
            Ok(())
        }
    }

    /// Concurrent `ProgramTokens::authenticates` calls serialize reloads under
    /// `reloading`, re-stat before reloading, never clobber a newer settings
    /// file with an in-flight older reload, and avoid duplicate reloads once a
    /// waiting caller observes the updated file stamp (ADR 0049; S7).
    #[test]
    fn concurrent_authenticates_serializes_reload_and_avoids_stale_clobber_or_duplicate_reload() {
        let env = TestEnv::new();
        let product_version = ProductVersion::parse("1.4.0").unwrap();
        let home = Home::new(env.home().to_owned());
        let per_major = home.per_major(&product_version);
        std::fs::create_dir_all(&per_major).unwrap();
        let config_path = per_major.join(USER_CONFIGURATION_FILE);
        std::fs::write(
            &config_path,
            "version = \"0.1\"\n\n[settings]\ndaemon.program_tokens = [\"op://vault/t1/tok\"]\n",
        )
        .unwrap();

        let v1_started = Arc::new(Notify::new());
        let release_v1 = Arc::new(Notify::new());
        let v1_resolves = Arc::new(AtomicUsize::new(0));
        let v2_resolves = Arc::new(AtomicUsize::new(0));

        let provider = Arc::new(GatedProvider {
            v1_started: Arc::clone(&v1_started),
            release_v1: Arc::clone(&release_v1),
            v1_resolves: Arc::clone(&v1_resolves),
            v2_resolves: Arc::clone(&v2_resolves),
        });
        let factory = Arc::new(move |_inputs: &crate::secrets::ProviderInputs<'_>| {
            Arc::clone(&provider) as Arc<dyn SecretProvider>
        });

        let handler_per_major = per_major.clone();
        let handler_config = config_path.clone();
        let handler_started = Arc::clone(&v1_started);
        let handler_release = Arc::clone(&release_v1);
        let contribution = Contribution::new("test-program-tokens-race")
            .with_secret_provider(Provider::OnePassword, factory)
            .with_handler(Handler::new(
                &RACE_OP,
                move |_params: Value, context: CallContext| {
                    let per_major = handler_per_major.clone();
                    let config_path = handler_config.clone();
                    let v1_started = Arc::clone(&handler_started);
                    let release_v1 = Arc::clone(&handler_release);
                    async move {
                        let tokens = ProgramTokens::new(
                            &per_major,
                            context.engine().clone(),
                            TaskOwner::root(BlockingPolicy::Inline),
                            Masks::default().for_run(Redaction::On),
                        );

                        // 1. Start an initial reload on config v1 and hold it
                        //    mid-flight inside the Secret provider.
                        let mut t1 = tokio::spawn({
                            let tokens = tokens.clone();
                            async move { tokens.authenticates(TOKEN_V1).await }
                        });
                        tokio::select! {
                            () = v1_started.notified() => {}
                            res = &mut t1 => {
                                panic!("t1 finished early ({res:?}) before GatedProvider::resolve was called");
                            }
                        }

                        // 2. Replace the config file with v2 (different length so
                        //    `FileStamp` changes even on coarse mtime filesystems).
                        std::fs::write(
                            &config_path,
                            "version = \"0.1\"\n\n[settings]\ndaemon.program_tokens = [\"op://vault/t2/tok\"]\n# updated-v2-stamp\n",
                        )
                        .unwrap();

                        // 3. Launch two concurrent callers against v2; both must
                        //    queue behind `reloading`.
                        let t2 = tokio::spawn({
                            let tokens = tokens.clone();
                            async move { tokens.authenticates(TOKEN_V2).await }
                        });
                        let t3 = tokio::spawn({
                            let tokens = tokens.clone();
                            async move { tokens.authenticates(TOKEN_V2).await }
                        });
                        for _ in 0..4 {
                            tokio::task::yield_now().await;
                        }

                        // 4. Release the v1 reload and await all three callers.
                        release_v1.notify_one();
                        let (r1, r2, r3) = tokio::join!(t1, t2, t3);
                        let old_after = tokens.authenticates(TOKEN_V1).await;
                        let new_after = tokens.authenticates(TOKEN_V2).await;

                        Ok::<Value, CallError>(json!({
                            "r1": r1.unwrap(),
                            "r2": r2.unwrap(),
                            "r3": r3.unwrap(),
                            "old_after": old_after,
                            "new_after": new_after,
                        }))
                    }
                },
            ));

        let identity = Identity {
            product: Product::Collie,
            product_version,
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(crate::info::contribution())
            .with(contribution);
        let engine = Engine::new(identity, &composition).unwrap();

        let reply = runtime().block_on(async {
            let dependencies = Dependencies {
                environment: std::collections::BTreeMap::new(),
                keychain: Keychain::absent(),
                home,
                clock: Clock::paused(env.start_time()),
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: crate::politeness::PolitenessOptions::default(),
            };
            let (network, dialer) = transport::in_memory();
            let talk = async {
                let (reader, mut writer) = dialer.connect().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let hello = json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "sdk_typescript",
                        "needs": "collie",
                        "product_version": "1.4.0",
                    }
                });
                let call = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": RACE_OP.name,
                    "params": {},
                });
                let mut payload = serde_json::to_vec(&hello).unwrap();
                payload.push(b'\n');
                payload.extend(serde_json::to_vec(&call).unwrap());
                payload.push(b'\n');
                writer.write_all(&payload).await.unwrap();
                let _hello_reply = lines.next_line().await.unwrap().unwrap();
                let call_reply = lines.next_line().await.unwrap().unwrap();
                writer.shutdown().await.unwrap();
                serde_json::from_str::<Value>(&call_reply).unwrap()
            };
            let (served, observed) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                talk
            );
            served.unwrap();
            observed
        });

        assert_eq!(reply["result"]["r1"], json!(true), "{reply}");
        assert_eq!(reply["result"]["r2"], json!(true), "{reply}");
        assert_eq!(reply["result"]["r3"], json!(true), "{reply}");
        assert_eq!(reply["result"]["old_after"], json!(false), "{reply}");
        assert_eq!(reply["result"]["new_after"], json!(true), "{reply}");
        assert_eq!(v1_resolves.load(Ordering::SeqCst), 1);
        assert_eq!(
            v2_resolves.load(Ordering::SeqCst),
            1,
            "second concurrent caller should reuse the reloaded v2 snapshot instead of reloading twice"
        );
    }
}
