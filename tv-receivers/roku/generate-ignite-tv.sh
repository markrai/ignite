#!/usr/bin/env sh
# Builds the Ignite TV Roku package and offers a prompted sideload (asks before replacing an app).
# Pass --zip-only to skip the prompt.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ "${1:-}" = "--zip-only" ]; then
  exec python3 -B "$here/package.py"
fi
exec python3 -B "$here/package.py" --upload-prompt "$@"
