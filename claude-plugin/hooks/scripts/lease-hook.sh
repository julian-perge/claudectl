#!/usr/bin/env bash
# Soft leases on shared folders. Usage: lease-hook.sh <pre|post|end>
#
# hooks.json runs this for PreToolUse (pre), PostToolUse (post) and
# SessionEnd (end). `claudectl coord lease-hook` reads the hook payload on
# stdin, claims, checks and releases fleet leases on the folders listed in
# the repo's .claudectl/shared-paths, and prints at most an advisory
# message. See `src/coord/lease_hook.rs`.
#
# This script only exits 0 when claudectl is not on PATH, and ignores every
# failure, so the hook never blocks a tool call.
set +e
command -v claudectl >/dev/null 2>&1 || exit 0
claudectl coord lease-hook "${1:-}" 2>/dev/null || true
exit 0
