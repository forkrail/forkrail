//! Builds of a server's projects on GitHub's machines (`Project::builds_on_github`): the workflow
//! that a repository needs for it. It holds no secret: GitHub vouches for the run
//! (`crates/server/src/github.rs`), and the server hands it the build.

use crate::state::GitLink;

/// Where GitHub looks for it.
pub const WORKFLOW_PATH: &str = ".github/workflows/forkrail.yml";
/// Where the server answers a run, at the dashboard's address (the router's `builds.rs`).
pub const PATH: &str = "/_forkrail/build/";
/// How long a push waits for GitHub to start its run before the server builds it itself.
pub const PATIENCE_S: u64 = 180;

pub fn words(on: bool) -> &'static str {
    if on { "GitHub's machines (the Forkrail workflow)" } else { "this server" }
}

/// The workflow, for the dashboard at `dashboard`, whose server has a processor of type `arch`.
pub fn workflow(dashboard: &str, arch: &str) -> String {
    let machine = if arch == "aarch64" { "ubuntu-24.04-arm" } else { "ubuntu-latest" };
    let at = dashboard.trim_end_matches('/');
    format!(
        "# Builds each push on GitHub's machines, for the Forkrail server at the
# address below. It has no secrets and can't change the repository: GitHub
# tells the server whose push this is, and the server gives it that build.
name: Forkrail
on:
  push:
    branches: ['**']
  workflow_dispatch:
permissions:
  id-token: write
jobs:
  build:
    if: ${{{{ !github.event.deleted }}}}
    runs-on: {machine}
    timeout-minutes: 60
    steps:
      - run: curl -fsSL --retry 5 {at}{PATH}run.sh | bash -s -- {at}
"
    )
}

/// What the terminal says once it's on.
pub fn told(dashboard: &str, link: Option<&GitLink>) -> String {
    let file = workflow(dashboard, crate::place::processor().machine);
    let (repo, branch) = link.map_or(("", ""), |l| (l.repo.as_str(), l.production_branch.as_str()));
    format!(
        "Add this file to {repo} as {WORKFLOW_PATH}, on {branch} and on every branch you push:

{file}
A push that GitHub hasn't started within {} minutes is built on this server, and so is what doesn't
come from a push (a redeploy, a deploy from the terminal).",
        PATIENCE_S / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflow_names_the_server_and_nothing_secret() {
        let file = workflow("https://203.0.113.7:4747/", "x86_64");
        assert!(file.contains("curl -fsSL --retry 5 https://203.0.113.7:4747/_forkrail/build/run.sh | bash -s -- https://203.0.113.7:4747\n"), "{file}");
        assert!(file.contains("runs-on: ubuntu-latest") && file.contains("if: ${{ !github.event.deleted }}"));
        // Nothing but the right to say who it is.
        assert!(file.contains("permissions:\n  id-token: write\njobs:") && !file.contains("secrets."));
        assert!(workflow("https://a.example", "aarch64").contains("runs-on: ubuntu-24.04-arm"));
    }
}
