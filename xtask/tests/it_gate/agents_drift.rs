//! Fixture-workspace integration tests for `xtask agents-drift`
//! (spec #4542 / ticket #4547).

use crate::common::workspace::{Workspace, finding};

fn base_workspace() -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "justfile",
        b"lint:\n    @true\n\nalias l := lint\n\nbench *args:\n    @true\n",
    );
    workspace.write("STYLE.md", b"# Style\n");
    workspace.write("docs/testing/merging.md", b"# Merging\n");
    workspace.write(".agents/skills/ruff/SKILL.md", b"# Ruff\n");
    workspace.write(
        "docs/agents/issue-tracker.md",
        b"# Tracker\n\nSee [Merging](../testing/merging.md) and [External](https://example.com).\n",
    );
    workspace.write(
        "AGENTS.md",
        b"# Repo\n\nRun `just lint`, `just l`, or `just bench compare`.\n\
          Read [`STYLE.md`](STYLE.md), [Tracker](docs/agents/issue-tracker.md), \
          [Ruff](.agents/skills/ruff/SKILL.md), and [Global](~/.agents/AGENTS.md).\n",
    );
    workspace
}

#[test]
fn valid_agent_instructions_and_guides_pass() {
    let workspace = base_workspace();

    let outcome = workspace.xtask(&["agents-drift"]);

    assert_eq!(outcome.findings(), Vec::new(), "{}", outcome.stdout);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[test]
fn unknown_just_recipe_in_agents_md_fails() {
    let workspace = base_workspace();
    workspace.write(
        "AGENTS.md",
        b"# Repo\n\nRun `just compare` or `just nonexistent-recipe --fast`.\n",
    );

    let outcome = workspace.xtask(&["agents-drift"]);

    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert_eq!(
        outcome.findings(),
        vec![
            finding("agents-drift-unknown-recipe", "AGENTS.md:3"),
            finding("agents-drift-unknown-recipe", "AGENTS.md:3"),
        ]
    );
}

#[test]
fn broken_local_markdown_links_in_agents_md_and_docs_agents_fail() {
    let workspace = base_workspace();
    workspace.write(
        "AGENTS.md",
        b"# Repo\n\nRead [Missing](docs/does-not-exist.md).\n",
    );
    workspace.write(
        "docs/agents/issue-tracker.md",
        b"# Tracker\n\nSee [Broken](../testing/missing.md#anchor).\n",
    );

    let outcome = workspace.xtask(&["agents-drift"]);

    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert_eq!(
        outcome.findings(),
        vec![
            finding("agents-drift-broken-link", "AGENTS.md:3"),
            finding("agents-drift-broken-link", "docs/agents/issue-tracker.md:3"),
        ]
    );
}

#[test]
fn nonexistent_skill_document_link_in_agents_md_fails() {
    let workspace = base_workspace();
    workspace.write(
        "AGENTS.md",
        b"# Repo\n\nLoad [Missing skill](.agents/skills/does-not-exist/SKILL.md).\n",
    );

    let outcome = workspace.xtask(&["agents-drift"]);

    assert_eq!(outcome.code, 1, "{}", outcome.stdout);
    assert_eq!(
        outcome.findings(),
        vec![finding("agents-drift-missing-skill", "AGENTS.md:3")]
    );
}
