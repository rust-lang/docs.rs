_touch-env:
    touch .env

_ensure_db_migrated:
    #!/usr/bin/env bash
    set -euo pipefail

    case "$DOCSRS_CLI_MODE" in
      local)
        just sqlx-migrate-run
        ;;
      docker)
        just cli-db-migrate
        ;;
      *)
        echo "Invalid CLI mode: $DOCSRS_CLI_MODE" >&2
        echo "Expected one of: local, docker" >&2
        exit 2
        ;;
    esac

# Generate the icon list the web crate's build script reads from the vendored Font Awesome metadata.
# One line per icon: its name followed by the free styles it exists in.
[group('assets')]
update-fontawesome-icons:
    jq -r 'to_entries | sort_by(.key)[] | "\(.key) \(.value.free | sort | join(" "))"' \
      crates/bin/docs_rs_web/assets/fontawesome/icons.json \
      > crates/bin/docs_rs_web/assets/fontawesome/icons.txt
