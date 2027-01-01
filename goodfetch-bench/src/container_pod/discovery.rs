//! Discover run members even when a runtime fails part way through a listing.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::process::Command;

use super::{ContainerPodError, ContainerRuntime};

#[derive(Clone, Copy)]
enum Kind {
    Container,
    Pod,
    Network,
}

impl Kind {
    fn list(self) -> [&'static str; 2] {
        match self {
            Self::Container => ["ps", "-a"],
            Self::Pod => ["pod", "ps"],
            Self::Network => ["network", "ls"],
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Pod => "pod",
            Self::Network => "network",
        }
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct MemberId(String);

impl MemberId {
    const SHORT: usize = 12;
    const FULL: usize = 64;

    fn parse(id: &str) -> Option<Self> {
        (matches!(id.len(), Self::SHORT | Self::FULL)
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| Self(id.to_owned()))
    }
}

type Ids = BTreeSet<MemberId>;

struct Reply {
    stdout: Vec<u8>,
    status: Result<(), ContainerPodError>,
}

#[derive(Default)]
struct Members {
    known: Ids,
    candidates: Ids,
}

impl Members {
    fn unique(mut self) -> Ids {
        // Keep distinct full IDs, but never pass their abbreviated forms too.
        if self.known.iter().all(|id| id.0.len() == MemberId::FULL) {
            return self.known;
        }
        let aliases: Vec<_> = self
            .known
            .iter()
            .filter(|id| id.0.len() == MemberId::FULL)
            .map(|id| MemberId(id.0[..MemberId::SHORT].to_owned()))
            .collect();
        for alias in aliases {
            self.known.remove(&alias);
        }
        self.known
    }
}

pub(super) struct Discovery<'a> {
    runtime: ContainerRuntime,
    binary: &'a OsStr,
    label_key: &'a str,
    label_value: &'a str,
    failures: Vec<String>,
}

impl<'a> Discovery<'a> {
    pub(super) fn new(
        runtime: ContainerRuntime,
        binary: &'a OsStr,
        label_key: &'a str,
        label_value: &'a str,
    ) -> Self {
        Self {
            runtime,
            binary,
            label_key,
            label_value,
            failures: Vec::new(),
        }
    }

    fn label_filter(&self) -> String {
        format!("label={}={}", self.label_key, self.label_value)
    }

    pub(super) fn count_containers(&self) -> Result<u32, ContainerPodError> {
        let mut containers = Members::default();
        self.list(Kind::Container, &self.label_filter(), &mut containers)?;
        Ok(u32::try_from(containers.unique().len()).unwrap_or(u32::MAX))
    }

    pub(super) fn cleanup(mut self) -> Result<u32, ContainerPodError> {
        let filter = self.label_filter();
        let mut containers = Members::default();
        self.discover(Kind::Container, &filter, &mut containers);
        let mut groups = Members::default();
        let kind = match self.runtime {
            ContainerRuntime::Podman => Kind::Pod,
            ContainerRuntime::Docker => Kind::Network,
        };
        self.discover(kind, &filter, &mut groups);
        let groups = self.resolve(kind, groups, &Ids::new());
        let known = match self.runtime {
            ContainerRuntime::Podman => {
                for pod in &groups {
                    self.discover(Kind::Container, &format!("pod={}", pod.0), &mut containers);
                }
                let containers = self.resolve(Kind::Container, containers, &groups);
                self.remove(&["rm", "-f", "--volumes", "-t", "0"], &containers);
                self.remove(&["pod", "rm", "-f", "-t", "0"], &groups);
                containers.len().max(groups.len())
            }
            ContainerRuntime::Docker => {
                let containers = self.resolve(Kind::Container, containers, &Ids::new());
                self.remove(&["rm", "-f", "--volumes"], &containers);
                self.remove(&["network", "rm"], &groups);
                containers.len()
            }
        };
        let survivors = u32::try_from(known).unwrap_or(u32::MAX);
        if self.failures.is_empty() {
            Ok(survivors)
        } else {
            Err(ContainerPodError::InspectionFailed {
                survivors,
                detail: self.failures.join("; "),
            })
        }
    }

    fn run(&self, args: &[&str]) -> Reply {
        let failure = |detail| ContainerPodError::CommandFailed {
            runtime: self.runtime.binary().to_owned(),
            action: args.join(" "),
            detail,
        };
        match Command::new(self.binary).args(args).output() {
            Ok(out) => Reply {
                stdout: out.stdout,
                status: if out.status.success() {
                    Ok(())
                } else {
                    let detail = String::from_utf8_lossy(&out.stderr);
                    Err(failure(format!("{}: {}", out.status, detail.trim())))
                },
            },
            Err(error) => Reply {
                stdout: Vec::new(),
                status: Err(failure(error.to_string())),
            },
        }
    }

    fn remove(&mut self, command: &[&str], ids: &Ids) {
        if ids.is_empty() {
            return;
        }
        let mut args = command.to_vec();
        args.extend(ids.iter().map(|id| id.0.as_str()));
        if let Err(error) = self.run(&args).status {
            self.failures.push(error.to_string());
        }
    }

    fn discover(&mut self, kind: Kind, filter: &str, members: &mut Members) {
        if let Err(error) = self.list(kind, filter, members) {
            self.failures.push(error.to_string());
        }
    }

    fn list(
        &self,
        kind: Kind,
        filter: &str,
        members: &mut Members,
    ) -> Result<(), ContainerPodError> {
        let [first, second] = kind.list();
        let out = self.run(&[
            first,
            second,
            "--filter",
            filter,
            "--no-trunc",
            "--format",
            "{{.ID}}",
        ]);
        // A truncated full ID can look like a short ID. Only a newline commits
        // a record from a failed command. Decode each independently of its tail.
        let ids = if out.status.is_ok() {
            &mut members.known
        } else {
            &mut members.candidates
        };
        for line in out.stdout.split_inclusive(|&byte| byte == b'\n') {
            let record = match line.strip_suffix(b"\n") {
                Some(id) => id.strip_suffix(b"\r").unwrap_or(id),
                None if out.status.is_ok() => line,
                None => continue,
            };
            if let Ok(id) = str::from_utf8(record)
                && let Some(id) = MemberId::parse(id)
            {
                ids.insert(id);
            }
        }
        out.status
    }

    fn resolve(&mut self, kind: Kind, mut members: Members, pods: &Ids) -> Ids {
        // A successful sibling query already proves membership. Resolve full
        // candidates before their short aliases so each identity is checked once.
        while let Some(candidate) = members.candidates.pop_last() {
            if members
                .known
                .range::<MemberId, _>(&candidate..)
                .next()
                .is_some_and(|id| id.0.starts_with(&candidate.0))
            {
                continue;
            }
            match self.confirm(kind, &candidate, pods) {
                Ok(id) => {
                    members.known.insert(id);
                }
                Err(error) => self.failures.push(error.to_string()),
            }
        }
        members.unique()
    }

    fn confirm(
        &self,
        kind: Kind,
        candidate: &MemberId,
        pods: &Ids,
    ) -> Result<MemberId, ContainerPodError> {
        // Generic inspect can resolve a name or an object of a different kind.
        let command = [kind.name(), "inspect", &candidate.0];
        let out = self.run(&command);
        out.status?;
        let failure = |detail| ContainerPodError::ParseFailed {
            action: command.join(" "),
            detail,
        };
        let [item]: [serde_json::Value; 1] =
            serde_json::from_slice(&out.stdout).map_err(|err| failure(err.to_string()))?;
        let id = item["Id"]
            .as_str()
            .and_then(MemberId::parse)
            .filter(|id| id.0.len() == MemberId::FULL && id.0.starts_with(&candidate.0))
            .ok_or_else(|| failure("unconfirmed ID".to_owned()))?;
        let labels = match kind {
            Kind::Container if item["Config"].is_object() => {
                // Podman can leave the infra container unlabelled. A conflicting
                // run label is never evidence for this run.
                let labels = &item["Config"]["Labels"];
                if labels.get(self.label_key).is_none()
                    && let Some(pod) = item["Pod"].as_str().and_then(MemberId::parse)
                    && pods.contains(&pod)
                {
                    return Ok(id);
                }
                labels
            }
            Kind::Pod if item["State"].is_string() => &item["Labels"],
            Kind::Network if item["Driver"].is_string() => &item["Labels"],
            _ => return Err(failure("unconfirmed object kind".to_owned())),
        };
        if labels[self.label_key].as_str() != Some(self.label_value) {
            return Err(failure("unconfirmed label".to_owned()));
        }
        Ok(id)
    }
}
