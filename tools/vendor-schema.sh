#!/usr/bin/env bash
#
# Refresh the vendored BIDS schema and metaschemas from their pinned upstream commits.
#
# bidslake embeds committed, in-tree inputs so that builds stay fully offline:
#   - the compiled BIDS schema      (bids-standard/bids-schema)
#   - BIDS metaschemas, one per release under third_party/bids-specification/versions/
#     (bids-standard/bids-specification), each pinned to that release's tag commit and
#     stored beside the release's SCHEMA_VERSION, the schema_version it describes. The
#     bundled schema's own release must be among them; crates/bids-schema/build.rs embeds
#     every directory there, so adding a release is a new directory and a re-run.
# They live in *different* upstream repos and are maintained separately, so each file is
# pinned by its own `.pinned-commit`. This script re-fetches every file at its pin.
# Run it only to update the vendored copies (e.g. after bumping a pin); normal builds
# never touch the network.
#
# To bump a pin: edit the relevant `.pinned-commit`, then re-run this script and commit.
#
# Requires the GitHub CLI (`gh`), authenticated.
set -euo pipefail
cd "$(dirname "$0")/.."

# Keep in sync with SCHEMA_VERSION_DIR in crates/bids-schema/build.rs.
SCHEMA_VERSION_DIR=1.11.1

schema_pin=$(tr -d '[:space:]' < third_party/bids-schema/.pinned-commit)
echo "schema     pin: ${schema_pin}  (bids-standard/bids-schema)"

# Fetch raw file content at a specific commit. repo=$1 path=$2 ref=$3 out=$4
fetch() {
  gh api -H "Accept: application/vnd.github.raw" "repos/$1/contents/$2?ref=$3" > "$4"
}

fetch bids-standard/bids-schema \
  "versions/${SCHEMA_VERSION_DIR}/schema.json" "${schema_pin}" \
  "third_party/bids-schema/versions/${SCHEMA_VERSION_DIR}/schema.json"

# To add a release: mkdir third_party/bids-specification/versions/<X.Y.Z>, put the commit its
# vX.Y.Z tag points at in a .pinned-commit there, and re-run.
for dir in third_party/bids-specification/versions/*/; do
  meta_pin=$(tr -d '[:space:]' < "${dir}.pinned-commit")
  echo "metaschema pin: ${meta_pin}  (bids-standard/bids-specification, ${dir})"
  fetch bids-standard/bids-specification "src/metaschema.json" "${meta_pin}" "${dir}metaschema.json"
  fetch bids-standard/bids-specification "src/schema/SCHEMA_VERSION" "${meta_pin}" "${dir}SCHEMA_VERSION"
done

echo "Refreshed. Review the diff and commit."
