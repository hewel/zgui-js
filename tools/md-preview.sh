#!/usr/bin/env bash
set -euo pipefail

if (( $# > 1 )); then
  echo 'Usage: bun run dev:md-preview [file.md]' >&2
  exit 2
fi
files=()
if (( $# )); then files=("$(realpath -e -- "$1")"); fi
cd "$(dirname "$0")/.."
bun run build --app md-preview

# Each preview owns one socket, inaccessible to other users; concurrent viewers never share files.
runtime=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/md-preview.XXXXXXXX")
socket=$runtime/page.sock
backend_pid=
cleanup() {
  if [[ -n $backend_pid ]]; then
    kill "$backend_pid" 2>/dev/null || :
    wait "$backend_pid" 2>/dev/null || :
  fi
  rm -rf -- "$runtime"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
coproc PAGE { exec cargo run --locked --offline -p zgui-static-render --example md_preview -- "$socket" "${files[@]}"; }
backend_pid=$PAGE_PID
if ! IFS= read -r ready <&"${PAGE[0]}" || [[ $ready != READY ]]; then
  echo 'Markdown renderer did not open its socket' >&2
  exit 1
fi
cargo run --locked --offline -p zgui-host --bin zgui-host -- \
  --bundle apps/examples/md-preview/dist --bind-socket "mdPreview=$socket"
