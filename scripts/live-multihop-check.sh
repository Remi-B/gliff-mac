#!/usr/bin/env bash
# Live SSH multi-hop checks (task 12): reproducible one- and two-bastion
# ProxyJump routes to an unmodified gliff-server, with failure and teardown
# checks. See scripts/live_multihop.py for the topology and every scenario.
#
# usage: scripts/live-multihop-check.sh HOST USER IDENTITY ACTION [SCENARIO]...
#   setup      generate throwaway keys and start two bastion containers
#              (Docker on this Mac); authorize the test key on HOST
#   list       scenario names
#   check      run all or the named scenarios; evidence in build/live-multihop/
#   teardown   remove the owned Docker resources, agent and test authorization
#
# HOST is reached with IDENTITY only for setup, teardown and leftover checks;
# the routes under test use their own keys and a private SSH config
# (GLIFF_SSH_CONFIG, honoured by builds with the `test-ssh-config` feature).
# The helper uses the normal known hosts. Route keys live in the gliff-multihop
# child of GLIFF_MULTIHOP_DIR (default ~/.cache) and are removed by teardown.
# `check` takes the shared Omarchy lock (../.omarchy-lock) while it runs.
set -euo pipefail
source "$(dirname "$0")/lib.sh"
cd "$GLIFF_ROOT"
require_command cargo
require_command docker
require_command python3
[[ $# -ge 4 ]] || { sed -n '6,13p' "$0" >&2; exit 2; }
exec python3 scripts/live_multihop.py "$@"
