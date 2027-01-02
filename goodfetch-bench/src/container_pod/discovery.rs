//! Discover run members even when a runtime fails part way through a listing.

use std::collections::{BTreeMap, BTreeSet};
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

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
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

    fn short(&self) -> Self {
        Self(self.0[..Self::SHORT].to_owned())
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.0.starts_with(&other.0) || other.0.starts_with(&self.0)
    }

    fn listed_in_full_pod(&self, pod: &Self, pods: &Pods) -> bool {
        pod.0.len() == Self::FULL && pods.get(pod).is_some_and(|ids| ids.contains(self))
    }
}

type Ids = BTreeSet<MemberId>;
type Pods = BTreeMap<MemberId, Ids>;

struct Reply {
    stdout: Vec<u8>,
    status: Result<(), ContainerPodError>,
}

enum Verification {
    Owned { id: MemberId, pod: Option<MemberId> },
    Conflict { id: MemberId, pod: Option<MemberId> },
}

#[derive(Default)]
struct Members {
    known: Ids,
    candidates: Ids,
}

impl Members {
    // Both kinds of complete record can identify a parent to protect. Only
    // successful listings authorize removal without an independent inspection.
    fn include_pod(&mut self, listed: Self) -> Ids {
        let ids = listed.known.union(&listed.candidates).cloned().collect();
        self.known.extend(listed.known);
        self.candidates.extend(listed.candidates);
        ids
    }

    fn unique(mut self) -> Ids {
        // Keep distinct full IDs, but never pass their abbreviated forms too.
        if self.known.iter().all(|id| id.0.len() == MemberId::FULL) {
            return self.known;
        }
        let aliases: Vec<_> = self
            .known
            .iter()
            .filter(|id| id.0.len() == MemberId::FULL)
            .map(MemberId::short)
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
    protected_pods: Ids,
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
            protected_pods: Ids::new(),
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
        let groups = self.resolve(kind, groups, &Pods::new());
        let known = match self.runtime {
            ContainerRuntime::Podman => {
                let mut pods = Pods::new();
                for pod in groups {
                    let mut listed = Members::default();
                    self.discover(Kind::Container, &format!("pod={}", pod.0), &mut listed);
                    pods.insert(pod, containers.include_pod(listed));
                }
                let containers = self.resolve(Kind::Container, containers, &pods);
                let known = containers.len().max(pods.len());
                // Force-removing a pod also removes its foreign or unconfirmed members.
                let eligible = pods
                    .into_keys()
                    .filter(|pod| !self.protected_pods.contains(pod))
                    .collect();
                self.remove(&["rm", "-f", "--volumes", "-t", "0"], &containers);
                self.remove(&["pod", "rm", "-f", "-t", "0"], &eligible);
                known
            }
            ContainerRuntime::Docker => {
                let containers = self.resolve(Kind::Container, containers, &Pods::new());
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

    fn resolve(&mut self, kind: Kind, mut members: Members, pods: &Pods) -> Ids {
        let mut resolved = BTreeMap::new();
        let mut conflicts = Vec::new();
        let mut unconfirmed = Ids::new();
        // Inspect partial results even when a successful pod query lists the
        // same member. A prefix sorts before every full ID it could denote.
        // Only the exact ID returned by inspection can be deduplicated.
        while let Some(candidate) = members.candidates.pop_first() {
            match self.confirm(kind, &candidate, pods) {
                Ok(Verification::Owned { id, pod }) => {
                    members.candidates.remove(&id);
                    if candidate.0.len() == MemberId::SHORT
                        && let Some(parent) = pod.filter(|p| candidate.listed_in_full_pod(p, pods))
                    {
                        resolved.insert(candidate, (id.clone(), parent));
                    }
                    members.known.insert(id);
                }
                Ok(Verification::Conflict { id, pod }) => {
                    members.candidates.remove(&id);
                    conflicts.push((id, pod));
                }
                Err(error) => {
                    unconfirmed.insert(candidate);
                    self.failures.push(error.to_string());
                }
            }
        }
        // Compare both inspections before narrowing a short listing. Explicit
        // full records and inspected parent links always protect their pods.
        for (id, pod) in conflicts {
            let short = id.short();
            members.known.remove(&short);
            members.known.remove(&id);
            self.failures
                .push(format!("container {} has a conflicting run label", id.0));
            let parent_confirmed = pod.as_ref().is_some_and(|p| id.listed_in_full_pod(p, pods));
            let peer = resolved.get(&short);
            for (parent, listed) in pods {
                let distinct_member = parent_confirmed
                    && peer.is_some_and(|(other, owner)| other != &id && owner == parent);
                let implicated = listed.contains(&id)
                    || (listed.contains(&short) && !distinct_member)
                    || pod.as_ref().is_some_and(|p| parent.overlaps(p));
                if implicated && self.protected_pods.insert(parent.clone()) {
                    self.failures.push(format!(
                        "skipped pod {} to preserve its conflicting member",
                        parent.0
                    ));
                }
            }
        }
        // A successful listing can confirm the exact record despite a failed
        // inspection. Check before deduplication drops known short IDs.
        unconfirmed.retain(|id| !members.known.contains(id));
        if !unconfirmed.is_empty() {
            for (parent, listed) in pods {
                if !listed.is_disjoint(&unconfirmed) {
                    self.protected_pods.insert(parent.clone());
                }
            }
        }
        members.unique()
    }

    fn confirm(
        &self,
        kind: Kind,
        candidate: &MemberId,
        pods: &Pods,
    ) -> Result<Verification, ContainerPodError> {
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
        let (labels, pod) = match kind {
            Kind::Container if item["Config"].is_object() => {
                // Podman can leave the infra container unlabelled. A conflicting
                // run label is never evidence for this run.
                let labels = &item["Config"]["Labels"];
                let pod = item["Pod"].as_str().and_then(MemberId::parse);
                if let Some(label) = labels[self.label_key].as_str()
                    && label != self.label_value
                {
                    return Ok(Verification::Conflict { id, pod });
                }
                if labels.get(self.label_key).is_none()
                    && pod.as_ref().is_some_and(|pod| pods.contains_key(pod))
                {
                    return Ok(Verification::Owned { id, pod });
                }
                (labels, pod)
            }
            Kind::Pod if item["State"].is_string() => (&item["Labels"], None),
            Kind::Network if item["Driver"].is_string() => (&item["Labels"], None),
            _ => return Err(failure("unconfirmed object kind".to_owned())),
        };
        if labels[self.label_key].as_str() != Some(self.label_value) {
            return Err(failure("unconfirmed label".to_owned()));
        }
        Ok(Verification::Owned { id, pod })
    }
}
