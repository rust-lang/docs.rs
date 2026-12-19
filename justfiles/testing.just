# just commands for CI & local development

# Benchmark a rustdoc page with ApacheBench.
[group('testing')]
bench-rustdoc-page host="http://127.0.0.1:8888":
    rm -rf ignored/cratesfyi-prefix/archive_cache/*
    ab \
      -n 10000 \
      -c 500 \
      {{ host }}/rayon/1.11.0/rayon/

# Build the crate fixtures required by the GUI test suite.
[group('testing')]
prepare-gui-tests:
    # The web server opens this local snapshot during startup. This keeps the
    # RustSec warning widget deterministic in browser tests.
    mkdir -p ignored
    if [ ! -d ignored/rustsec-advisory-db/.git ]; then git clone https://github.com/RustSec/advisory-db.git ignored/rustsec-advisory-db; fi
    just _ensure_db_migrated
    just _builder build update-toolchain
    just _builder build crate sysinfo 0.23.4
    just _builder build crate sysinfo 0.23.5
    just _builder build crate libtest 0.0.1
    just _builder build crate gethostname 1.1.0
    just _builder build crate lazy_static 1.5.0
    just _builder build crate owned-alloc 0.2.0
    just _builder build crate zbus 5.15.0
    just _builder build crate smallvec 0.6.4
    just _builder build add-essential-files
    just cli database alert set --alert-id 123 'Scheduled <em>maintenance</em>'

# Build the crate fixtures required by the GUI test suite.
# Faster version for testing locally for now.
[group('testing')]
prepare-gui-tests-fast:
    # The web server opens this local snapshot during startup. This keeps the
    # RustSec warning widget deterministic in browser tests.
    mkdir -p ignored
    if [ ! -d ignored/rustsec-advisory-db/.git ]; then git clone https://github.com/RustSec/advisory-db.git ignored/rustsec-advisory-db; fi
    just _ensure_db_migrated
    just import-release sysinfo 0.23.4
    just import-release sysinfo 0.23.5
    just import-release gethostname 1.1.0
    just import-release lazy_static 1.5.0
    just import-release owned-alloc 0.2.0
    just import-release zbus 5.15.0
    just import-release smallvec 0.6.4
    just cli database alert set --alert-id 123 'Scheduled <em>maintenance</em>'

# Run browser assertions against DOCSRS_WEB_SERVER_URL (defaults to the local web port).
[group('testing')]
run-gui-browser-tests *args:
    npm install --loglevel verbose
    npx --no-install puppeteer browsers install chrome
    node ./gui-tests/tester.js {{ args }}

# Run GUI tests with the web server on the host, reusing existing fixtures.
[group('testing')]
run-gui-tests *args: _ensure_db_migrated
    #!/usr/bin/env bash
    set -euo pipefail

    export SQLX_OFFLINE=true

    cargo build -p docs_rs_web

    web_pid=""

    cleanup() {
      if [ -n "$web_pid" ]; then
        kill -KILL "$web_pid" 2>/dev/null || true
        wait "$web_pid" 2>/dev/null || true
      fi
    }
    trap cleanup EXIT INT TERM

    cargo run -p docs_rs_web &
    web_pid=$!

    # Fail instead of waiting forever if the server fails to start.
    for _ in {1..100}; do
      if curl --silent --fail "$DOCSRS_WEB_SERVER_URL/" >/dev/null; then
        break
      fi
      if ! kill -0 "$web_pid" 2>/dev/null; then
        wait "$web_pid"
      fi
      sleep 0.2
    done

    curl --silent --fail "$DOCSRS_WEB_SERVER_URL/" >/dev/null
    just run-gui-browser-tests {{ args }}

# Run GUI tests against the packaged web-server Compose service.
[group('testing')]
run-gui-tests-e2e: compose-up-web run-gui-browser-tests

_build-test-binaries:
    #!/usr/bin/env bash
    set -euo pipefail

    export SQLX_OFFLINE=1
    cargo nextest run --no-run --workspace --locked

# Build and run the complete Rust workspace test suite.
[group('testing')]
run-tests: compose-up-resources _build-test-binaries
    #!/usr/bin/env bash
    set -euo pipefail

    export SQLX_OFFLINE=true

    export DOCSRS_INCLUDE_DEFAULT_TARGETS=false
    export DOCSRS_LOG=docs_rs=debug,rustwide=info
    export RUST_BACKTRACE=1
    export DOCSRS_PREFIX=ignored/cratesfyi-prefix
    export DOCSRS_RUSTSEC_ADVISORY_DB=ignored/rustsec-advisory-db
    export AWS_ACCESS_KEY_ID=cratesfyi
    export AWS_SECRET_ACCESS_KEY=secret_key

    cargo nextest run --workspace --locked --no-fail-fast

# Run stress-tests of sub-crates that have them.
#
# Should be migrated to some test-tagging (with nextest?) at some point
[group('testing')]
run-stress-tests:
    SQLX_OFFLINE=true cargo test -p docs_rs_storage --features stress-tests archive_index::tests::stress_tests

# Run all criterion benches in the workspace.
[group('testing')]
run-benches *args: compose-up-resources
    SQLX_OFFLINE=true cargo bench --workspace --features testing --locked {{ args }}

# Run ignored builder integration tests serially.
[group('testing')]
run-builder-tests: compose-up-resources
    #!/usr/bin/env bash
    set -euo pipefail

    export SQLX_OFFLINE=true

    export DOCSRS_INCLUDE_DEFAULT_TARGETS=true
    export DOCSRS_DOCKER_IMAGE=ghcr.io/rust-lang/crates-build-env/linux-micro
    export DOCSRS_LOG=docs_rs=debug,rustwide=info
    export RUST_BACKTRACE=1
    export DOCSRS_PREFIX=ignored/cratesfyi-prefix

    cargo nextest run --profile builder --locked --run-ignored only --workspace --test-threads=1

# Remove the migrated template and any schemas left behind by interrupted test runs.
[group('testing')]
clean-test-db-schema: compose-up-resources
    #!/usr/bin/env bash
    set -euo pipefail

    psql "$DOCSRS_DATABASE_URL" --set=ON_ERROR_STOP=1 <<'SQL'
        DROP SCHEMA IF EXISTS docs_rs_test_template CASCADE;

        -- `\gexec` takes the SQL statements found in the result of
        -- the query, and executes them.
        SELECT format('DROP SCHEMA IF EXISTS %I CASCADE;', schema_name)
        FROM information_schema.schemata
        WHERE schema_name ~ '^docs_rs_test_schema_'
        \gexec
    SQL

# Test migrations with both SQLx CLI and docs_rs_admin.
[group('testing')]
test-database-migrations:
    just sqlx-migrate-run
    just sqlx-check
    just sqlx-migrate-revert
    just cli-db-migrate
    just cli-db-migrate 0
