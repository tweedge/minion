# Implementation plan

The repository is built in small, sequential steps. Each step ends with a compiling, tested repository.

1. **Skeleton, config, state.** Cargo manifest, CLI parsing, configuration loading and validation, persistent per-PR state, work directory helpers.
2. **GitHub client.** GraphQL query for open pull requests with checks and merge state, repository resolution for owners and explicit lists, REST merge, pagination, mock-server tests.
3. **Policy and prompt.** Trusted-author matching, check tally, merge/agent/skip/wait decision, agent prompt builder, unit tests.
4. **Workspace and sandbox.** Throwaway clone, git inspection and push, container/host/custom sandbox execution with timeouts, agent attempt loop with completion checks and verification, tests with local repositories and fake commands.
5. **Engine.** One full pass over all configured repositories: decide, merge, run the agent job, update state, clean up, stay idempotent, with an end-to-end test against a local mock GitHub server.
6. **Application shell and docs.** Polling loop with graceful shutdown, example configuration, README, final quality checks, and a read-only dry run against GitHub.
