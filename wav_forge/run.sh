#!/usr/bin/env bash
# Build the release binary when it is missing or older than the sources, then run it.
# Paths given on the command line are added to the list at startup.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
bin="$here/src-tauri/target/release/wav-forge"

needs_build=0
if [[ ! -x "$bin" ]]; then
  needs_build=1
elif [[ -n "$(find "$here/src-tauri/src" "$here/src-tauri/Cargo.toml" "$here/src-tauri/build.rs" \
        "$here/src-tauri/tauri.conf.json" "$here/src-tauri/capabilities" "$here/src-tauri/icons" \
        "$here/ui" -newer "$bin" -print -quit 2>/dev/null)" ]]; then
  needs_build=1
fi

if [[ "$needs_build" == 1 ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
  ( cd "$here/src-tauri" && cargo build --release )
fi

exec "$bin" "$@"
