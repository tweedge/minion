<!--
Conventions for coding agents working in this repository.

Instructions are guidance, not enforcement. Each rule below names the check
that actually enforces it.
-->

## What this repository is

minion is a small, Linux-only pull request helper. It lists open pull requests from trusted authors on configured GitHub repositories, optionally merges completely green low-risk ones, and otherwise runs a coding agent in a [microsandbox](https://github.com/superradcompany/microsandbox) microVM against a throwaway clone so the agent can fix the failing pull request. Minion is the agent: it calls an OpenRouter-compatible model itself (the API key and the GitHub token stay on the host and never enter the VM) and executes the model's `bash` tool calls in the microVM (`src/host_agent.rs`, `src/sandbox.rs`). MicroVMs are the only sandbox: there is no host, container, or custom-wrapper backend and no external agent CLI mode. It never starts an agent when there is nothing to do.

## Rules

- **Keep it simple.** Plain functions and data over traits and generics; no
  dependency is added until a task needs one. Enforced by review (CODEOWNERS
  on `src/`).
- **Formatting and lints.** `cargo fmt --all --check` and
  `cargo clippy --locked --all-targets -- -D warnings`
  (`.github/workflows/ci.yml`).
- **Tests.** `cargo test --locked --all-targets` (same workflow). Every
  behaviour change needs a test in the module it changes or in `tests/`.
  Tests that boot real microVMs (microsandbox, KVM) are `#[ignore = "requires KVM and a microsandbox runtime"]` so CI runners without KVM stay green; run them on a host with `/dev/kvm`, the `msb` runtime and `libkrunfw`, and the `buildpack-deps:bookworm-scm` image cached (for example `sg kvm -c 'cargo test --locked --all-targets -- --ignored --test-threads=1'`).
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
- **A microVM never gets the GitHub token or the model API key.** The host clones and pushes and holds the model client; the microVM only sees what its OCI image contains, with the workspace bind-mounted at `/work`. `verify_command` runs in the same microVM as the attempt's `bash` calls.

## After changing the repository layout or gates

Run `goodbar audit . --online --write` and commit the updated
`goodbar.audit.json`, so the committed audit stays a true record of what the
tool reports. The audit record includes live branch-protection data, so run it
online from a checkout with a GitHub remote.
