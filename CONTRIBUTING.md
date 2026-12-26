# Contributing to Valkey Flow

Thank you for your interest in contributing to **Valkey Flow**.

Valkey Flow is a Rust-based asynchronous message-processing library built on Valkey Streams. It provides handler-based consumers, idempotent processing, crash recovery, bounded retries, dead-letter handling, and operational observability.

The project prioritizes correctness and predictable behavior under failures. Contributions are welcome in the form of bug fixes, reliability improvements, performance optimizations, documentation updates, additional tests, and carefully designed feature proposals.

This guide explains how to set up the development environment, run tests, maintain code quality, and submit contributions.

---

## Table of Contents

- Code of Conduct
- Before You Start
- Development Environment
- Getting Started
- Project Structure
- Running Tests
- Test Isolation and Fault Injection
- Code Quality Standards
- Design and Reliability Guidelines
- Performance Contributions
- Documentation Guidelines
- Submitting Changes
- Reporting Bugs
- Suggesting Features

---

## Code of Conduct

Contributors are expected to maintain a respectful and constructive environment.

Please:

- Be respectful when discussing technical decisions.
- Provide constructive and actionable feedback.
- Focus discussions on technical merit and project goals.
- Report issues clearly and professionally.
- Be open to alternative approaches and design discussions.

Harassment, personal attacks, and disrespectful behavior are not acceptable.

## Before You Start

Before making significant changes:

1. Check existing issues and pull requests to avoid duplicating work.
2. Read the README to understand the architecture, guarantees, and current limitations.
3. Identify the component affected by your proposed change.
4. For significant architectural changes, open an issue first to discuss the proposed approach.

Small documentation fixes and isolated bug fixes generally do not require prior discussion.

Please distinguish between implemented functionality and proposed features when discussing changes.

## Development Environment

### Prerequisites

You will need:

- **Rust:** Rust 1.88 or later, using the stable toolchain.
- **Cargo:** Included with the Rust toolchain.
- **Docker:** Required for running Valkey locally.
- **Docker Compose:** Required to start the development services.
- **Git:** For version control.

Install Rust through [rustup](https://rustup.rs/).

Verify your installation:

```bash
rustc --version
cargo --version
docker --version
docker compose version
```

### Valkey Services

The project uses two separate Valkey instances:

| Instance | Default Port | Purpose |
|---|---:|---|
| Main Valkey | 6379 | Normal development and integration tests |
| Chaos Valkey | 6380 | Fault-injection tests |

Start both services:

```bash
docker compose up -d
```

Verify that they are running:

```bash
docker compose ps
```

The separation is important because fault-injection commands can affect every client connected to the same Valkey server.

**Never run fault-injection tests against a shared development or production instance.**

## Getting Started

### 1. Fork and Clone

Fork the repository on GitHub, then clone your fork:

```bash
git clone https://github.com/<your-username>/Valkey-Flow.git
cd Valkey-Flow
```

Add the original repository as an upstream remote:

```bash
git remote add upstream https://github.com/AhmedHawash321/Valkey-Flow.git
```

Verify your remotes:

```bash
git remote -v
```

### 2. Configure Environment Variables

The project supports environment-based connection configuration.

Normal development and integration tests use:

```text
VALKEY_URL=redis://127.0.0.1:6379
```

Fault-injection tests use:

```text
CHAOS_VALKEY_URL=redis://127.0.0.1:6380
```

Both variables have default endpoints, so a local `.env` file is not required when using the default Docker Compose configuration.

If you override either endpoint, make sure it points to the appropriate dedicated instance.

### 3. Verify the Project

Run the test suite:

```bash
cargo test
```

Build the examples:

```bash
cargo build --examples
```

Run the multiple-consumer example:

```bash
cargo run --example multiple_consumers
```

## Project Structure

The main source layout is organized by responsibility:

```text
valkey-flow/
├── .github/
│   └── workflows/
│       └── rust-tests.yml
├── benches/
│   └── load_test.rs
├── examples/
│   ├── host_pipeline_bench.rs
│   ├── host_xadd_bench.rs
│   └── multiple_consumers.rs
├── src/
│   ├── consumer/
│   │   └── worker.rs
│   ├── producer/
│   │   └── writer.rs
│   ├── reliability/
│   │   ├── config.rs
│   │   ├── idempotency.rs
│   │   ├── parser.rs
│   │   ├── recovery.rs
│   │   ├── retry.rs
│   │   ├── runner.rs
│   │   └── types.rs
│   ├── stream/
│   │   ├── group.rs
│   │   └── handler.rs
│   ├── lib.rs
│   ├── logic.rs
│   ├── message.rs
│   └── telemetry.rs
├── tests/
│   ├── consumer_tests.rs
│   ├── latency_tests.rs
│   ├── metrics_tests.rs
│   ├── reconnect_tests.rs
│   └── recovery_tests.rs
├── Cargo.toml
└── docker-compose.yml
```

When contributing, keep changes within the appropriate module whenever possible.

For example:

- `consumer/`: Message consumption, connection handling, and worker lifecycle.
- `producer/`: Stream publishing helpers.
- `stream/`: Stream groups and message-handler abstractions.
- `reliability/`: Idempotency, ownership, retries, recovery, and configuration.
- `telemetry.rs`: Metrics and observability.
- `tests/`: Integration and fault-injection coverage.
- `benches/`: Performance benchmarks.

Avoid introducing unnecessary cross-module dependencies.

## Running Tests

Testing is particularly important because Valkey Flow handles asynchronous message processing, concurrent ownership transitions, and failure recovery.

Contributions that introduce or modify behavior should include appropriate tests.

### Integration Tests

Start the development environment:

```bash
docker compose up -d
```

Run the complete test suite:

```bash
cargo test
```

The current integration test suite contains 19 tests:

| Test File | Tests | Main Coverage |
|---|---:|---|
| `consumer_tests.rs` | 5 | Consumption, crash before ACK, recovery, and poison messages |
| `recovery_tests.rs` | 11 | Idempotency, ownership races, timeouts, stale entries, and quarantine |
| `reconnect_tests.rs` | 1 | Consumer reconnection after a dropped connection |
| `latency_tests.rs` | 1 | Recovery behavior while the server is temporarily paused |
| `metrics_tests.rs` | 1 | Metrics consistency |

### Running Individual Test Suites

You can run a specific integration test binary:

```bash
cargo test --test consumer_tests
cargo test --test recovery_tests
cargo test --test metrics_tests
```

Fault-injection suites:

```bash
cargo test --test reconnect_tests
cargo test --test latency_tests
```

Make sure the dedicated Chaos Valkey instance is available before running the fault-injection suites.

### Unit Tests

When adding unit tests, keep them close to the implementation they cover.

Run library unit tests with:

```bash
cargo test --lib
```

## Test Isolation and Fault Injection

Fault-injection tests intentionally disrupt server behavior to verify recovery mechanisms.

Currently, the following tests use fault injection:

- `reconnect_tests.rs`: Uses `CLIENT KILL` to terminate normal client connections.
- `latency_tests.rs`: Uses `CLIENT PAUSE` to temporarily interrupt command processing.

These commands affect the entire Valkey server, not only the connection that issued them.

For this reason:

- Normal integration tests must use port `6379`.
- Fault-injection tests must use port `6380`.
- Do not run `reconnect_tests` and `latency_tests` simultaneously against the same Chaos instance.
- Do not use the Chaos instance for unrelated tests while a fault-injection test is running.
- Never point fault-injection tests at production or shared development infrastructure.

Cargo normally executes separate integration test binaries sequentially. However, independent Cargo processes, external test runners, or CI jobs may still overlap.

The dedicated Chaos instance prevents these tests from disrupting the normal development server, but it does not eliminate conflicts between simultaneous fault-injection runs.

### Inspecting the Environment

Check service status:

```bash
docker compose ps
```

Inspect logs:

```bash
docker compose logs
```

Restart the environment:

```bash
docker compose down
docker compose up -d
```

Run fault-injection tests only against local, disposable Valkey instances.

## Code Quality Standards

All contributions should follow standard Rust conventions and remain consistent with the existing codebase.

Before submitting a pull request, run the following checks.

### Formatting

```bash
cargo fmt --all -- --check
```

To apply formatting:

```bash
cargo fmt --all
```

### Static Analysis

```bash
cargo clippy --all-targets -- -D warnings
```

### Build Examples

```bash
cargo build --examples
```

### Tests

```bash
cargo test
```

Please resolve formatting issues, compiler warnings, and test failures introduced by your changes.

The repository's GitHub Actions workflow also runs the project's build and test checks. Contributions should preserve CI compatibility.

## Design and Reliability Guidelines

Valkey Flow prioritizes correctness and predictable behavior under failure.

Changes involving message processing, concurrency, or recovery should follow these principles.

### 1. Message Delivery Semantics

Valkey Flow provides **at-least-once delivery**, not exactly-once external side effects.

Repeated delivery is possible, so handlers should be designed to be idempotent.

When modifying message processing, consider:

- Duplicate delivery.
- Idempotent handling.
- Acknowledgment timing.
- Pending message recovery.
- Consumer ownership.
- Failures between processing and acknowledgment.

Do not introduce documentation or code claims that overstate the delivery guarantees.

### 2. Idempotency and Ownership

Changes to idempotency logic must preserve safe behavior under retries and concurrent processing.

Consider:

- Duplicate message detection.
- Atomic state transitions.
- Ownership tokens.
- Lock acquisition and release.
- Lease expiration and renewal.
- Completion-marker expiration.
- Concurrent processing attempts.
- Recovery after partial failures.

A stale worker must not be allowed to commit a completion or dead-letter transition after losing ownership.

### 3. Consumer and Recovery Protocol

Regular consumers and recovery workers must preserve consistent message-processing semantics.

Pay particular attention to:

- Pending-entry validation.
- Stale-message claiming through `XAUTOCLAIM`.
- Ownership verification.
- Heartbeat and lease renewal.
- Handler cancellation after ownership loss.
- Safe acknowledgment.
- Graceful shutdown.

Avoid changes that allow regular consumption and recovery to process the same message concurrently without the required ownership protections.

### 4. Atomic Operations and Lua Scripts

When multiple Valkey state changes must succeed together, consider whether a Lua script is required.

The claim, finish, and dead-letter operations rely on atomic state transitions.

Changes to Lua scripts should be reviewed carefully for:

- Key and argument consistency.
- Ownership validation.
- Atomicity.
- Duplicate handling.
- Failure behavior.
- Correct acknowledgment ordering.

Avoid introducing intermediate states that could lead to lost messages, inconsistent ownership, or duplicate state transitions.

### 5. Retry and Dead-Letter Handling

Changes to retry behavior should preserve predictable failure handling.

Consider:

- Maximum delivery limits.
- Retry semantics and delays.
- Poison messages.
- Dead-letter deduplication.
- Malformed-message quarantine.
- Raw payload preservation where appropriate.
- Ownership validation before moving messages to the DLQ.

Remember that delivery counts represent deliveries or claims, not necessarily handler failures.

### 6. Reconnection and Graceful Shutdown

Changes to connection handling should account for transient failures and interrupted operations.

Consider:

- Exponential backoff.
- Recovery-loop reconnection.
- Cancellation behavior.
- In-flight message handling.
- Pending entries after shutdown.
- Timeouts and permanent errors.

Graceful shutdown should not silently acknowledge unfinished work.

### 7. Observability

New behavior should be observable where appropriate.

Prefer structured logging and meaningful metrics that help operators understand:

- Processing failures.
- Retry activity.
- Recovery operations.
- Message-processing latency.
- Connection failures.
- Ownership contention.
- Dead-letter activity.

Avoid logging sensitive message contents, credentials, or other private information.

## Performance Contributions

Performance improvements are welcome, but they must be supported by reproducible measurements.

The project includes a load benchmark:

```bash
cargo bench --bench load_test
```

You can configure the number of consumers using the `CONSUMERS` environment variable.

PowerShell:

```powershell
$env:CONSUMERS=16
cargo bench --bench load_test
```

Linux/macOS:

```bash
CONSUMERS=16 cargo bench --bench load_test
```

When submitting a performance-related change:

1. Explain the suspected bottleneck.
2. Describe the proposed change and why it should improve performance.
3. Provide the benchmark configuration.
4. Include before-and-after measurements where possible.
5. Mention the hardware, operating system, and Valkey version.
6. Explain trade-offs affecting reliability, memory usage, and latency.

Keep benchmark comparisons consistent.

Use equivalent workloads, message counts, consumer configurations, Valkey versions, and handler behavior.

Do not sacrifice correctness or delivery guarantees for throughput without explicitly documenting and discussing the trade-off.

## Documentation Guidelines

Documentation changes should:

- Reflect the actual implementation.
- Use accurate terminology for delivery guarantees.
- Include reproducible commands where possible.
- Explain configuration requirements.
- Distinguish implemented features from planned work.
- Avoid unsupported performance or reliability claims.
- Document any new environment variables or operational requirements.

If a change modifies configuration, architecture, test behavior, or operational requirements, update the relevant documentation.

## Submitting Changes

### 1. Create a Branch

Create a descriptive branch from the latest upstream `main`:

```bash
git checkout main
git pull upstream main
git checkout -b fix/reconnect-handling
```

Examples:

```text
feature/consumer-recovery
fix/idempotency-race
test/malformed-message-recovery
docs/update-contributing-guide
perf/batch-processing
```

### 2. Make Your Changes

Keep changes focused and avoid unrelated refactoring in the same pull request.

Prefer small, understandable commits.

### 3. Verify Your Changes

Before submitting, run:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo build --examples
cargo test
```

Also ensure that relevant fault-injection tests use the dedicated Chaos Valkey instance.

### 4. Commit Your Changes

Use clear commit messages describing the change:

```bash
git add .
git commit -m "fix: improve reconnect handling"
```

Suggested commit prefixes:

| Prefix | Purpose |
|---|---|
| `feat:` | New functionality |
| `fix:` | Bug fixes |
| `test:` | Test additions or modifications |
| `refactor:` | Internal code restructuring |
| `perf:` | Performance improvements |
| `docs:` | Documentation changes |
| `chore:` | Maintenance tasks |

### 5. Push Your Branch

```bash
git push origin fix/reconnect-handling
```

### 6. Open a Pull Request

Open a pull request against the original repository's `main` branch.

A good pull request should include:

- A clear description of the problem.
- The proposed solution.
- The reason for the implementation approach.
- Relevant test coverage.
- Benchmark results when applicable.
- Compatibility or configuration considerations.
- Any changes to delivery guarantees or failure behavior.

For reliability-related changes, explain how the implementation behaves under retries, concurrent ownership transitions, and partial failures.

Keep pull requests focused and easy to review.

## Reporting Bugs

When reporting a bug, include:

- A clear and descriptive title.
- Steps to reproduce the issue.
- Expected behavior.
- Actual behavior.
- Relevant error messages or logs.
- Rust and Valkey versions.
- Operating system and environment details.
- Whether the issue is reproducible.
- The relevant test conditions and workload.

For concurrency or reliability bugs, include enough information to understand the affected ownership, retry, and recovery paths.

Please do not include credentials, access tokens, or sensitive message data in issue reports.

## Suggesting Features

Feature suggestions are welcome.

When proposing a feature, explain:

1. The problem it addresses.
2. The expected behavior.
3. Why it would be useful.
4. Whether it changes existing behavior or delivery guarantees.
5. Potential implementation considerations.
6. Testing requirements and possible trade-offs.

Features affecting message delivery, concurrency, or recovery should receive particular attention to correctness, backward compatibility, and operational safety.

---

## Final Notes

Valkey Flow is an evolving project. Contributions should help improve its reliability, maintainability, performance, and operational clarity.

Thank you for helping make Valkey Flow better.