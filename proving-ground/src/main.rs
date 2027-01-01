//! The Proving ground (ADRs 0025, 0032 and 0063): the website Goodfetch owns
//! and generates from a seed, with its task list and its oracle. Its command
//! line and HTTP are the interface every caller sees: `serve` binds an
//! address, prints one JSON line, and serves each page family on its own host
//! name, the task list at `/tasks` and the oracle at `/oracle`, beside its
//! network fixtures: forward proxies, a DNS fixture and a watched target.
//! `tasks` prints one seed's task list and exits; `firefox-profile` writes a
//! Firefox profile logged in on the seeded login and exits.

mod access;
mod adversarial;
mod agent;
mod authority;
mod blackhole;
mod browser_builds;
mod browser_pages;
mod catalog;
mod certificates;
mod challenges;
mod clean_up;
mod client_hello;
mod clock;
mod codecs;
mod command;
mod connection_record;
mod consent;
mod consistency;
mod crawl;
mod digest;
mod directory;
mod dns;
mod encodings;
mod exchange;
mod extraction;
mod files;
mod firefox_profile;
mod fonts;
mod forward_proxy;
mod generator;
mod google_hosts;
mod handmade;
mod hostile;
mod html;
#[expect(
    unreachable_pub,
    dead_code,
    reason = "the same source is test support's public interface (`proving_ground_format`) and the conformance harness's reader of the observations' requests, which the Proving ground writes through `observation`"
)]
mod interface;
mod languages;
mod launch_switches;
mod linger;
mod locales;
mod login;
mod markdown;
mod model;
mod network;
mod network_fixture;
mod observation;
mod online;
mod oracle;
mod output;
mod page_load;
mod payments;
mod portal;
mod protection;
mod push;
mod quotes;
mod raw;
mod raw_site;
mod rendered;
mod replay;
mod robots;
mod route;
mod schedule;
mod search;
mod server;
mod site;
mod site_tools;
mod solvers;
mod sync;
mod tap;
mod task;
mod tls_provider;
mod totp;
mod version;
mod websub;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use clap::Parser as _;

use crate::browser_builds::BrowserBuilds;
use crate::command::{Command, Copy, FirefoxProfile, NetworkProfile, Serve, Shaper, Tasks};
use crate::network::{Loss, Network, Profile};
use crate::observation::ObservationMode;
use crate::online::Online;
use crate::server::{Server, StopSignal};
use crate::site::{AllowedResetPeer, CopyState, Site};
use crate::task::TaskList;

fn main() -> Result<()> {
    match Command::parse() {
        Command::Serve(serve) => run(&serve),
        Command::Tasks(Tasks { seed }) => output::line(&TaskList::new(
            version::VERSION,
            seed,
            &Site::every_task(seed, None),
        )),
        Command::FirefoxProfile(FirefoxProfile {
            seed,
            time_step,
            out,
        }) => firefox_profile::write(&out, &login::seeded_session(seed, time_step)),
    }
}

/// Builds the runtime `serve` runs on, then serves until stopped.
fn run(serve: &Serve) -> Result<()> {
    let Serve {
        seed,
        copy,
        address,
        network_profile,
        loss,
        shaper,
        ref browser_builds,
        ref online_config,
        workers,
        benchmark_observations,
        allow_reset_peer,
    } = *serve;
    let observation_mode = if benchmark_observations {
        ObservationMode::BenchmarkCounters
    } else {
        ObservationMode::Full
    };
    let mut runtime = goodfetch_runtime::multi_thread();
    runtime.enable_all();
    if let Some(workers) = workers {
        runtime.worker_threads(workers.get());
    }
    let runtime = runtime.build().context("building the Tokio runtime")?;
    let builds = match browser_builds {
        Some(folder) => BrowserBuilds::read(folder)?,
        None => BrowserBuilds::default(),
    };
    let copy_state = match (copy, online_config, allow_reset_peer) {
        (Copy::Online, _, Some(_)) => bail!("the online copy takes no --allow-reset-peer"),
        (Copy::Online, Some(path), None) => CopyState::Online(Box::new(online(path)?)),
        (Copy::Online, None, None) => bail!("the online copy needs --online-config"),
        (Copy::Local, Some(_), _) => bail!("the local copy takes no --online-config"),
        (Copy::Local, None, peer) => CopyState::Local {
            allowed_reset_peer: peer.map(AllowedResetPeer::new).transpose()?,
        },
    };
    runtime.block_on(shape_and_serve(
        seed,
        address,
        NetworkShaping {
            profile: network_profile,
            loss,
            shaper,
        },
        builds,
        copy_state,
        observation_mode,
    ))
}

/// The online copy of the configuration at `path`, each vendor's secret
/// read from the variable its section names.
fn online(path: &Path) -> Result<Online> {
    #[expect(
        clippy::disallowed_methods,
        reason = "`serve` reads its online configuration once, on its main thread, before its runtime starts"
    )]
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the online configuration {}", path.display()))?;
    let config = online::Config::parse(&text)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "main is the one reader of the environment (ADR 0059): the vendors' secrets"
    )]
    let secret = |name: &str| std::env::var(name).ok();
    Online::new(&config, secret)
}

/// Network shaping options passed to [`shape_and_serve`].
struct NetworkShaping {
    profile: NetworkProfile,
    loss: Loss,
    shaper: Shaper,
}

/// Listens for the stop signals, shapes and calibrates the network, binds
/// the server behind it, serves until stopped, then undoes the shaping. A
/// stop signal that arrives while it starts is acted on once it has
/// reported its address, so the shaping is undone then too.
async fn shape_and_serve(
    seed: u64,
    address: SocketAddr,
    shaping: NetworkShaping,
    builds: BrowserBuilds,
    copy_state: CopyState,
    observation_mode: ObservationMode,
) -> Result<()> {
    let NetworkShaping {
        profile: network_profile,
        loss,
        shaper,
    } = shaping;
    let stop_signal = StopSignal::listen()?;
    let profile = match network_profile.round_trip() {
        Some((name, round_trip)) => Some(Profile::new(name, round_trip, loss)),
        None if loss.is_some() => bail!("a loss needs a shaped network profile, such as `rtt-0`"),
        None => None,
    };
    let (network, server) = match (profile, shaper) {
        (None, _) => (
            Network::unshaped(),
            Server::bind(address, None, seed, builds, copy_state, observation_mode).await?,
        ),
        (Some(profile), Shaper::Proxy) => {
            let network = Network::proxy(profile, seed, address).await?;
            let reached_on = network.proxy_address().map(|proxy| proxy.port());
            let behind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
            (
                network,
                Server::bind(
                    behind,
                    reached_on,
                    seed,
                    builds,
                    copy_state,
                    observation_mode,
                )
                .await?,
            )
        }
        (Some(profile), Shaper::Netem) => {
            let server =
                Server::bind(address, None, seed, builds, copy_state, observation_mode).await?;
            (
                Network::netem(profile, server.address().port()).await?,
                server,
            )
        }
    };
    let outcome = serve(server, &network, seed, stop_signal).await;
    let stopped = network.stop().await;
    outcome.and(stopped)
}

/// Binds the network fixtures beside the server, prints the output line
/// (with every host name the site serves and its certificate authority, so a
/// caller maps each name to the address and trusts the authority with no
/// further request), and serves until `stop_signal` is received.
async fn serve(
    server: Server,
    network: &Network,
    seed: u64,
    stop_signal: StopSignal,
) -> Result<()> {
    let upstream = server.address();
    let reached = network.proxy_address().unwrap_or(upstream);
    let network_report =
        serde_json::to_value(network.report()).context("reporting the network profile")?;
    let (fixtures, line) = server.bind_fixtures(reached, seed, network_report).await?;
    output::line(&line)?;
    tokio::select! {
        () = server.run(stop_signal) => {}
        () = network.forward(upstream) => {}
        () = fixtures.run() => {}
    }
    Ok(())
}
