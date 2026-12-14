# Fresh-machine onboarding

This is the canonical bootstrap entry point for a new workstation or a fresh coding-agent environment. Complete this document before implementation work. The objective is a reproducible machine that can build, test, inspect, and operate this repository without rediscovering tooling mid-campaign.

## 1. Preflight rule

1. Clone the repository and enter its root.
2. Confirm the intended repository/branch and fetch current `origin/main`.
3. Read `AGENTS.md` (authoritative guide) and `CONTEXT.md` before changing code.
4. Install/verify the machine prerequisites below as needed for your task.
5. Restore dependencies from lockfiles/pins (`cargo fetch --locked`); do not casually upgrade them during bootstrap.
6. Run full baseline verification before production integration or release. During isolated product exploration, run `cargo run` to iterate on the desktop experience directly without blocking on full simulation/release gates.

Credentials, API keys, signing material, account logins, licensed models/assets, and other secrets are machine/user responsibilities. Never commit them.

## 2. Supported host and prerequisites

**Primary host:** Windows 10/11; native Rust desktop application.

**Required machine tools**
- Git
- Rust stable toolchain (README baseline 1.85+) with Cargo
- Windows SDK / MSVC build tools as required by the Rust Windows target
- PowerShell

**Task-dependent / optional tools**
- `cargo-audit` when performing dependency/security review


## 3. Agent setup

- Load repository instructions before acting. Prefer committed repository state over chat history.
- Repository-local skills: `goal`.
- Agent adapter/config directories present in this repository should be discovered and used in-place; do not duplicate them globally unless the harness cannot load repository-local configuration.
- Relevant committed agent surfaces: `.agent/`, `.agents/`, `.cargo/`, `.claude/`, `.kimi-code/`, `.opencode/`.
- MCP policy: No root `.mcp.json` is committed. The application and tests are native; do not add browser-oriented MCPs without a task-specific reason.
- Keep MCP/plugin authority narrow. Documentation/diagnostic MCPs are not permission to change architecture, bypass tests, or publish.
- Authentication for GitHub and coding-agent CLIs is configured separately on the machine. Never write tokens into tracked files.

## 4. Bootstrap

Run the repository's pinned bootstrap, not an improvised dependency upgrade:

```powershell
rustup show
cargo fetch --locked
cargo build --locked
```

The SQLite dependency is vendored through `rusqlite`'s bundled feature; no system SQLite install should be necessary.


## 5. Editor/LSP baseline

Use rust-analyzer with the repository toolchain. Keep rustfmt and Clippy available and treat warnings in validation as defects where the repo gate does.

The editor is optional; the language servers are not. Agents should have diagnostics/type information available before editing non-trivial code.

## 6. Baseline verification

```powershell
cargo fmt -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo test --locked --bin copyit sim_journeys -- --test-threads 1
cargo build --locked --release
```

A fresh machine is considered **development-ready** only when the applicable non-external gates above pass. Hardware/device/signing/account gates may remain explicitly blocked if the repository already classifies them that way.

## 7. Fresh-agent instruction

Use this operating rule when handing the repository to a new agent:

> Read `AGENTS.md` first for the **Product First, Engineering Second** philosophy and security/storage invariants, then use `ONBOARDING.md` to bootstrap any missing machine prerequisites. For isolated exploration, run `cargo run` and iterate on the experience; for production integration, run the full verification gates and record any genuine environment blockers honestly.
