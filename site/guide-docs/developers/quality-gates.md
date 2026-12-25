# Quality Gates

Ironloom preserves strict validation through Cargo formatting, Clippy, tests, dependency policy, vulnerability audit, schemas, documentation build, Docker build, Helm render, and SonarCloud analysis.

## Local Gates

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
just test
cargo run -p ironloom-schemas -- --check
cargo deny check
cargo audit
just scripts-test
npm run docs:build
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

## Recipe Shortcuts

- `just external-probe` uses real bound runtime credentials to read GitHub source-of-truth repository state and poll SonarCloud quality and issue state.
- `just gates` runs the common local gates for format, Clippy, tests, schemas, SonarCloud bootstrap script behavior, docs, Helm, dependency policy, and vulnerability audit. On every system it needs Docker, because the script tests start real containers.
- `just test` runs the Rust tests with all features. On Linux it starts PostgreSQL and OpenFGA for the run and removes them afterwards, so it needs Docker, and `scripts/linux-test-setup.sh` once. On a Mac, the tests that need these services are skipped for now, and the output counts them.
- `just test-linux` runs the tests with all features in a small Ubuntu 24.04 virtual machine through Lima, as a normal user in a delegated cgroup.
- Pull request titles must be Conventional Commits, because the title becomes the commit on `main`. `scripts/check-commit-messages.sh` checks this in CI.

## Publishing Gates

- Docker Buildx builds `docker/ironloom-runtime/Dockerfile`.
- Helm publishes `deploy/helm/ironloom` as an OCI chart.
- GitHub Pages publishes the VitePress public site.
- SonarCloud receives Rust LCOV coverage from `cargo llvm-cov` and a generated Clippy JSON report from the same lint command enforced by CI.
- Docs-site files are analyzed by SonarCloud but excluded from coverage accounting so Rust LCOV remains the quality gate signal.
- After the SonarCloud scan, CI waits for the scanner compute-engine task and prints the quality gate status and each condition of the analysis this run uploaded. A pull request is judged by its own quality gate and a branch push by its branch's gate; an older analysis or another branch's result never counts.
- CI verifies the `vannadii_ironloom` SonarCloud project before scanning, creates it when SonarCloud returns 404, and aligns the SonarCloud main branch with the GitHub default branch. If a stale non-main branch with the target name already exists, CI deletes that branch before renaming the SonarCloud main branch and verifies the result.
- A pull request fails when SonarCloud has no quality gate result for it. A branch push whose gate is `NONE` is judged against the organization default gate, using the measures of the same analysis. Missing or unreadable values, unknown comparisons, and violated conditions all fail.
- The runtime external probe uses the same organization default gate fallback when SonarCloud returns `NONE`, so live probes report passed or failed instead of leaving the quality gate pending.
- The `SONAR_TOKEN` secret must be able to create/read the project, manage the main branch, submit analysis, read the quality gate, read organization quality gates, and read project measures; it does not need permission to modify quality gates.
