#!/usr/bin/env bash
# Local alias; CI calls run_lume_tests.sh directly.
exec "$(dirname "${BASH_SOURCE[0]}")/run_lume_tests.sh" "$@"
