<!--
Conventions for coding agents working in this repository.

Instructions are guidance, not enforcement. Each rule below names the check
that actually enforces it.
-->

## What this repository is

minion is a small, Linux-only pull request helper. It lists open pull requests from trusted authors on configured GitHub repositories, optionally merges completely green low-risk ones, and otherwise runs a coding agent inside a sandbox against a throwaway clone so the agent can fix the failing pull request. The agent is a user-supplied CLI (`agent.mode = "external"`, the default) or minion's built-in host loop (`agent.mode = "host"`), where minion calls an OpenRouter-compatible model with its API key kept on the host and executes the model's `bash` tool calls in the sandbox (`src/host_agent.rs`). It never starts an agent when there is nothing to do.

## Rules

- **Keep it simple.** Plain functions and data over traits and generics; no
  dependency is added until a task needs one. Enforced by review (CODEOWNERS
  on `src/`).
- **Formatting and lints.** `cargo fmt --all --check` and
  `cargo clippy --locked --all-targets -- -D warnings`
  (`.github/workflows/ci.yml`).
- **Tests.** `cargo test --locked --all-targets` (same workflow). Every
  behaviour change needs a test in the module it changes or in `tests/`.
- **Dependencies.** `cargo audit --deny warnings` and `cargo deny check`
  (`ci.yml`, supply-chain job) plus Dependabot (`.github/dependabot.yml`).
- **Unsafe code is forbidden.** `unsafe_code = "forbid"` in `Cargo.toml`.
- **Workflow security.** zizmor and actionlint run on every change
  (`.github/workflows/security.yml`); actions are pinned to commit SHAs
  (`actions-pinned`), and every workflow declares `permissions:` (`least-privilege`).
- **The gates and the oracle are reviewed.** `.github/CODEOWNERS` covers
  `.github/`, `scripts/`, `systemd/`, `src/`, `tests/` and the build files.
- **goodbar audits this repository.** `.github/workflows/goodbar.yml` runs the
  audit on every pull request and fails below grade B; `goodbar verify` fails
  when the committed `goodbar.audit.json` drifts.
- **The container sandbox never gets the GitHub token or the host agent's model API key.** The host clones and pushes; the container backend only sees the environment variable names listed in `agent.env`, with the token variable and, in host mode, `agent.api_key_env` filtered out. The `host` and `custom` backends inherit the host environment, so use them only with an agent you trust.

## After changing the repository layout or gates

Run `goodbar audit . --online --write` and commit the updated
`goodbar.audit.json`, so the committed audit stays a true record of what the
tool reports. The audit record includes live branch-protection data, so run it
online from a checkout with a GitHub remote.
