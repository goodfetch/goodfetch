//! A true external that ships as an image (TESTING.md, true externals), on
//! Linux: the image a pin file under `ci/` names, run through Docker or
//! Podman, as `ci/container.sh` picks it, its port published on a free
//! loopback port (ADR 0059's isolation: no fixed port). The image's
//! `fetch.sh` beside its pin file (`just fetch`) pulls it before ADR 0043's
//! deny; a missing engine or image fails the test with the command that
//! fixes it, never skips it. The container is removed when the value drops.

use std::process::{Command, Output};
use std::time::{Duration, Instant};

use goodfetch_test_support::{
    ContainerState, container_engine, container_logs, container_state, detached_run_args,
    force_remove_container, published_port,
};

/// How long the server may take to answer.
const START_DEADLINE: Duration = Duration::from_secs(30);

pub(crate) struct Container {
    engine: &'static str,
    id: String,
    url: String,
}

impl Container {
    /// Starts the image `pin` names, `ci/<name>/image.toml`'s text, with
    /// `arguments` after it, its `port` published on loopback, and waits
    /// until `ready`, a path on it, answers 200.
    pub(crate) fn start(pin: &str, port: u16, ready: &str, arguments: &[&str]) -> Self {
        let engine = container_engine();
        let image = image(pin);
        let output = run(Command::new(engine)
            // A server run as PID 1 may ignore SIGTERM: Podman's removal
            // then waits for its stop timeout before it kills it.
            .args(detached_run_args(false))
            .arg("--publish")
            .arg(format!("127.0.0.1::{port}"))
            .arg(&image)
            .args(arguments));
        assert!(
            output.status.success(),
            "{engine} cannot start {image}: {}; the `fetch.sh` beside its pin file pulls it",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let mut container = Self {
            engine,
            id,
            url: String::new(),
        };
        let host_port = published_port(engine, &container.id, &format!("{port}/tcp"));
        container.url = format!("http://127.0.0.1:{host_port}");
        container.wait_answering(ready);
        container
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    fn wait_answering(&self, ready: &str) {
        let started = Instant::now();
        let url = format!("{}{ready}", self.url);
        while ureq::get(&url).call().is_err() {
            if let ContainerState::Exited { exit_code } = container_state(self.engine, &self.id) {
                panic!(
                    "container {} exited early (code {exit_code:?}) before {url} answered: {}",
                    self.id,
                    self.logs()
                );
            }
            assert!(
                started.elapsed() < START_DEADLINE,
                "{url} did not answer within {START_DEADLINE:?}: {}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn logs(&self) -> String {
        container_logs(self.engine, &self.id)
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        force_remove_container(self.engine, &self.id);
    }
}

/// `repository@digest` from a pin file's text.
fn image(pin: &str) -> String {
    let pin: toml::Table = toml::from_str(pin).expect("the pin file is TOML");
    let field = |name: &str| {
        pin.get(name)
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| panic!("the pin file names its {name}"))
            .to_owned()
    };
    format!("{}@{}", field("repository"), field("digest"))
}

fn run(command: &mut Command) -> Output {
    command.output().expect("the container engine starts")
}
