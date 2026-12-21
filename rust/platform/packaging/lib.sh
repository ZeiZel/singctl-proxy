#!/usr/bin/env bash
# Shared helpers for the portable packaging layout scripts. These scripts
# never call sudo, never touch the network and never modify OS settings.
set -euo pipefail

die() {
	echo "error: $*" >&2
	exit 1
}

hash_file() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{print $1}'
	elif command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | awk '{print $1}'
	else
		die "sha256sum or shasum is required"
	fi
}
