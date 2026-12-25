set shell := ["bash", "-euo", "pipefail", "-c"]

image := env_var_or_default("IRONLOOM_IMAGE", "ironloom:local")
container := env_var_or_default("IRONLOOM_CONTAINER", "ironloom-local")
http_port := env_var_or_default("IRONLOOM_HTTP_PORT", "8080")
github_repository := env_var_or_default("IRONLOOM_GITHUB_REPOSITORY", "VannaDii/ironloom")

default:
    @just --list

fmt:
    cargo fmt --check

clippy:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

# Runs the tests with all features. The database tests get their services from Docker.
[linux]
test:
    scripts/with-test-services.sh scripts/linux-test-scope.sh cargo test --workspace --all-features

# Runs the tests with all features. The ones that need PostgreSQL or OpenFGA are skipped on a Mac for now.
[macos]
test:
    cargo test --workspace --all-features

# Runs the tests with all features on Linux in a small virtual machine (needs Lima).
test-linux *args:
    scripts/test-linux.sh {{args}}

# Builds the shipped Mac service, with the local model engine (needs Xcode's Metal toolchain).
mac-build:
    cargo build --locked --release -p ironloom-runtime --bin ironloom --features embedded-mistral

schemas:
    cargo run -p ironloom-schemas -- --check

scripts-test:
    bash tests/scripts/with_test_services_test.sh
    bash tests/scripts/check_commit_messages_test.sh
    bash tests/scripts/docker_build_runtime_test.sh
    bash tests/scripts/sonarcloud_project_bootstrap_test.sh
    bash tests/scripts/sonar_project_properties_test.sh
    bash tests/scripts/sonarcloud_quality_gate_report_test.sh

docs:
    npm run docs:build

helm:
    helm lint deploy/helm/ironloom
    helm template ironloom deploy/helm/ironloom >/dev/null

deny:
    cargo deny check

audit:
    cargo audit

security: deny audit

gates: fmt clippy test schemas scripts-test docs helm security

docker-build:
    IRONLOOM_IMAGE="{{image}}" ./scripts/docker-build-runtime.sh

docker-wait:
    @for attempt in {1..60}; do \
      if curl -fsS "http://127.0.0.1:{{http_port}}/healthz" >/dev/null 2>&1; then \
        echo "Ironloom health check passed"; \
        exit 0; \
      fi; \
      sleep 1; \
    done; \
    echo "Ironloom health check did not pass" >&2; \
    exit 1

external-probe:
    cargo run -p ironloom-runtime --bin ironloom -- external-probe "{{github_repository}}"

docker-logs:
    docker logs -f "{{container}}"

docker-stop:
    @docker rm -f "{{container}}" >/dev/null 2>&1 || true
    @echo "Stopped {{container}}"
