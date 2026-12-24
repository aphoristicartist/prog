#!/usr/bin/env bash
# check-rmcp-features.sh
#
# prog uses rmcp as an MCP client over connections prog itself controls. This
# guard fails when any workspace crate, with all features, enables an rmcp
# feature that would change that:
#
# - `auth*`: rmcp's OAuth client. prog reads credentials only from environment
#   variables named in the source profile.
# - `*reqwest*`, `*unix-socket*`: rmcp's bundled HTTP clients. prog sends MCP requests with its
#   own client, which applies its redirect, size, and time limits.
# - `server*`: prog is never an MCP server.
#
# Known vulnerabilities in rmcp are `cargo deny`'s job, not this script's.
#
# Usage: run from the repository root. No arguments.

set -euo pipefail

tree="$(cargo tree --workspace --all-features --target all -e features -i rmcp 2>&1)" || {
    printf 'check-rmcp-features: cargo tree failed:\n%s\n' "$tree" >&2
    exit 1
}

version="$(printf '%s\n' "$tree" | sed -n 's/^rmcp v\([0-9][^ ]*\).*/\1/p' | head -n 1)"
if [ -z "$version" ]; then
    printf 'check-rmcp-features: rmcp is not in the dependency tree:\n%s\n' "$tree" >&2
    exit 1
fi

forbidden="$(printf '%s\n' "$tree" | grep -oE 'rmcp feature "(auth[^"]*|[^"]*reqwest[^"]*|[^"]*unix-socket[^"]*|server[^"]*)"' | sort -u || true)"
if [ -n "$forbidden" ]; then
    printf 'check-rmcp-features: features prog must not use are enabled:\n%s\n' "$forbidden" >&2
    exit 1
fi

printf 'check-rmcp-features: rmcp %s without its OAuth, bundled HTTP clients, or server features\n' "$version"
