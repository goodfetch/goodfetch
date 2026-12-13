//! A pull request's acceptance of a tripped budget (ADR 0057's rule, as
//! amended by ADR 0133; [owner's answer](https://github.com/goodfetch/goodfetch/issues/130#issuecomment-6143249424)),
//! which `xtask size` ("Size increase") and `xtask perf` ("Performance
//! change") share. A tripped item passes only when
//!
//! - the body's section of the rule's heading (to the next heading of the
//!   same or a higher level) has a line naming the item's identifier, as the
//!   check's finding prints it, followed by a change at least the measured
//!   one, in the check's own unit, and then its reason;
//! - and a comment by the repository's owner, who accepts when merging (ADR
//!   0133): the user who owns it, or a member of the organization that does
//!   with the repository's `admin` permission (as every owner of the
//!   organization has; ADR 0133's note of 2026-10-22), says the rule's phrase
//!   and names the pull request's head SHA, in full or abbreviated to at
//!   least 7 characters. An agent that posts with
//!   the owner's token posts as the owner, so this is the convention the
//!   owner keeps, not a proof of who wrote the comment.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::github::{Api, List};

pub(crate) struct PullRequest<'a> {
    pub(crate) api: Api<'a>,
    /// `owner/name`.
    pub(crate) repository: &'a str,
    pub(crate) number: u64,
}

/// Which section and which comment accept a check's tripped items.
pub(crate) struct Rule {
    /// The section's heading, compared without case.
    pub(crate) heading: &'static str,
    /// What the accepting comment says, compared without case.
    pub(crate) phrase: &'static str,
}

/// What the pull request accepts. It is saved as JSON when a job reads it
/// before denying outbound traffic (`xtask perf pull-request`).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Acceptance {
    /// The section's lines.
    section: Vec<String>,
    /// Whether a comment accepts the section on the pull request's head.
    accepted_on_head: bool,
}

/// The comment author GitHub reports for a user's repository's owner.
const OWNER: &str = "OWNER";
/// The comment author GitHub reports for an organization's members, its
/// owners included.
const MEMBER: &str = "MEMBER";
/// The repository permission every owner of its organization has.
const ADMIN: &str = "admin";
/// Git's shortest abbreviation of an object name.
const SHORTEST_SHA: usize = 7;
const FULL_SHA: usize = 40;

#[derive(Deserialize)]
struct PullRequestBody {
    body: Option<String>,
    head: Head,
}

#[derive(Deserialize)]
struct Head {
    sha: String,
}

#[derive(Deserialize)]
struct Comment {
    body: Option<String>,
    author_association: String,
    user: Option<User>,
}

#[derive(Deserialize)]
struct User {
    login: String,
}

#[derive(Deserialize)]
struct RepositoryPermission {
    permission: String,
}

impl PullRequest<'_> {
    /// Reads the body, the head and every comment through GitHub's interface.
    pub(crate) fn read(&self, rule: &Rule) -> Result<Acceptance> {
        let pull_request: PullRequestBody = self
            .api
            .get(&format!("/repos/{}/pulls/{}", self.repository, self.number))
            .with_context(|| format!("reading pull request #{}", self.number))?;
        let comments: Vec<Comment> = self
            .api
            .get_all(
                &format!("/repos/{}/issues/{}/comments", self.repository, self.number),
                List::Array,
            )
            .with_context(|| format!("reading the comments of #{}", self.number))?;
        let mut accepted_on_head = false;
        for comment in comments
            .iter()
            .filter(|comment| accepts(comment, rule, &pull_request.head.sha))
        {
            if self.by_owner(comment)? {
                accepted_on_head = true;
                break;
            }
        }
        Ok(Acceptance {
            section: section(
                pull_request.body.as_deref().unwrap_or_default(),
                rule.heading,
            ),
            accepted_on_head,
        })
    }

    /// Whether the repository's owner wrote `comment`: GitHub marks a user's
    /// repository's owner OWNER, but an organization's owners only MEMBER, so
    /// a member counts when they administer the repository. The repository's
    /// permission stands in for the organization's role, which a fine-grained
    /// token without organization access cannot read.
    fn by_owner(&self, comment: &Comment) -> Result<bool> {
        if comment.author_association == OWNER {
            return Ok(true);
        }
        let (Some(user), MEMBER) = (&comment.user, comment.author_association.as_str()) else {
            return Ok(false);
        };
        let permission: Option<RepositoryPermission> = self
            .api
            .find(&format!(
                "/repos/{}/collaborators/{}/permission",
                self.repository, user.login
            ))
            .with_context(|| {
                format!("reading {}'s permission on {}", user.login, self.repository)
            })?;
        Ok(permission.is_some_and(|permission| permission.permission == ADMIN))
    }
}

#[derive(Deserialize)]
struct CommitPull {
    number: u64,
    merge_commit_sha: Option<String>,
}

/// The pull request that merged `commit` into its branch, when one did: the
/// commit's pull request whose merge commit it is.
pub(crate) fn merged_by(api: &Api<'_>, repository: &str, commit: &str) -> Result<Option<u64>> {
    let pulls: Vec<CommitPull> = api
        .get(&format!("/repos/{repository}/commits/{commit}/pulls"))
        .with_context(|| format!("reading the pull requests of {commit}"))?;
    Ok(pulls
        .into_iter()
        .find(|pull| pull.merge_commit_sha.as_deref() == Some(commit))
        .map(|pull| pull.number))
}

impl Acceptance {
    /// What a change no pull request merged accepts: nothing.
    pub(crate) fn nothing() -> Self {
        Self {
            section: Vec::new(),
            accepted_on_head: false,
        }
    }

    /// Whether the item `id`, grown by `change`, is accepted: `listed`
    /// reads a change from the start of a text, with the length it read, and
    /// the first `+` after the identifier on a line of the section that gives
    /// one counts, when a reason follows it.
    pub(crate) fn accepts<T: PartialOrd>(
        &self,
        id: &str,
        change: &T,
        listed: impl Fn(&str) -> Option<(T, usize)>,
    ) -> bool {
        self.accepted_on_head
            && self
                .section
                .iter()
                .filter_map(|line| after_identifier(line, id))
                .filter_map(|rest| {
                    rest.match_indices('+').find_map(|(plus, _)| {
                        let listed_change = &rest[plus + 1..];
                        let (delta, read) = listed(listed_change)?;
                        let reason = &listed_change[read..];
                        reason.chars().any(char::is_alphanumeric).then_some(delta)
                    })
                })
                .any(|delta| delta >= *change)
    }

    /// Whether the item `id` is explicitly waived for `status` (e.g. `"removed"`
    /// or `"missing"`): the section has a line naming `id` whole, followed by
    /// `status` as a whole word (case-insensitive) and a non-empty reason, and
    /// the owner accepted the section on the pull request's head.
    pub(crate) fn accepts_status(&self, id: &str, status: &str) -> bool {
        self.accepted_on_head
            && self
                .section
                .iter()
                .filter_map(|line| after_identifier(line, id))
                .any(|rest| status_with_reason(rest, status))
    }
}

fn status_with_reason(rest: &str, status: &str) -> bool {
    let trimmed =
        rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-' | '—'));
    let Some(prefix) = trimmed.get(..status.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(status) {
        return false;
    }
    let after = &trimmed[status.len()..];
    if after.chars().next().is_some_and(is_identifier_character) {
        return false;
    }
    after.chars().any(char::is_alphanumeric)
}

/// Whether `comment` says the rule's phrase and names `head`; who wrote it is
/// [`PullRequest::by_owner`]'s question.
fn accepts(comment: &Comment, rule: &Rule, head: &str) -> bool {
    let body = comment.body.as_deref().unwrap_or_default();
    body.to_ascii_lowercase()
        .contains(&rule.phrase.to_ascii_lowercase())
        && body
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|word| names_head(word, head))
}

fn names_head(word: &str, head: &str) -> bool {
    (SHORTEST_SHA..=FULL_SHA).contains(&word.len())
        && word.chars().all(|character| character.is_ascii_hexdigit())
        && head.starts_with(&word.to_ascii_lowercase())
}

/// The lines under the heading `wanted`.
fn section(body: &str, wanted: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut level = None;
    for line in body.lines() {
        if let Some((heading_level, text)) = heading(line) {
            match level {
                Some(open) if heading_level <= open => break,
                None if text.eq_ignore_ascii_case(wanted) => {
                    level = Some(heading_level);
                    continue;
                }
                _ => {}
            }
        }
        if level.is_some() {
            lines.push(line.to_owned());
        }
    }
    lines
}

/// A Markdown ATX heading's level and text.
fn heading(line: &str) -> Option<(usize, &str)> {
    let line = line.trim_start();
    let level = line
        .chars()
        .take_while(|character| *character == '#')
        .count();
    let rest = &line[level..];
    ((1..=6).contains(&level) && (rest.is_empty() || rest.starts_with(' ')))
        .then(|| (level, rest.trim().trim_end_matches('#').trim()))
}

/// The rest of `line` after the identifier `id`, when the line names it
/// whole: no identifier character touches it on either side.
fn after_identifier<'a>(line: &'a str, id: &str) -> Option<&'a str> {
    let lower = line.to_ascii_lowercase();
    let id = id.to_ascii_lowercase();
    let start = lower
        .match_indices(&id)
        .map(|(start, _)| start)
        .find(|start| {
            let before = lower[..*start].chars().next_back();
            let after = lower[start + id.len()..].chars().next();
            !before.is_some_and(is_identifier_character)
                && !after.is_some_and(is_identifier_character)
        })?;
    Some(&line[start + id.len()..])
}

fn is_identifier_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '/')
}

/// A decimal number of at most `decimals` decimals at the start of `text`,
/// followed by `unit` (after optional spaces), in units of
/// `10^-decimals`: `1.10 MB` with 6 decimals is 1,100,000. Also gives the
/// length of what it read, the unit included.
pub(crate) fn decimal(text: &str, unit: &str, decimals: usize) -> Option<(u64, usize)> {
    let number_length = text
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(number_length);
    let spaces = rest.len() - rest.trim_start().len();
    if !rest.trim_start().starts_with(unit) {
        return None;
    }
    let read = number_length + spaces + unit.len();
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() || fraction.len() > decimals {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    let fraction: u64 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<decimals$}").parse().ok()?
    };
    whole
        .checked_mul(10_u64.checked_pow(u32::try_from(decimals).ok()?)?)
        .and_then(|units| units.checked_add(fraction))
        .map(|units| (units, read))
}
