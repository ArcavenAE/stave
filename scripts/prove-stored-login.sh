#!/usr/bin/env bash
# Does a login stored by the earlier release still read with this build?
# The earlier build writes a made-up secret, the new build reads it. This writes
# to the machine's own keyring, so it runs only on a throwaway GitHub runner.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true || "${RUNNER_ENVIRONMENT:-}" != github-hosted ]]; then
  echo "refusing: this writes to the platform keyring and runs only on a GitHub-hosted runner" >&2
  exit 2
fi
[[ $# -eq 2 ]] || { echo "usage: $0 <old-stave> <new-stave>" >&2; exit 2; }
old="$1" new="$2"
secret=made-up-secret-for-ci
unset STAVE_CLIENT_ID STAVE_CLIENT_SECRET STAVE_KEYRING STAVE_PROFILE
export STAVE_CONFIG="$RUNNER_TEMP/proof/config.toml"
export STAVE_AUDIT_DIR="$RUNNER_TEMP/proof/audit"
export STAVE_TOKEN_CACHE_DIR="$RUNNER_TEMP/proof/token-cache"

# limited <command...>: stop it after 60 seconds, so a keychain dialog cannot
# hang the job. A stopped command returns a status above 128.
limited() {
  "$@" <&0 &
  local pid=$! rc=0
  (sleep 60 && kill -TERM "$pid") >/dev/null 2>&1 &
  local watchdog=$!
  wait "$pid" || rc=$?
  kill "$watchdog" >/dev/null 2>&1 || true
  return "$rc"
}
fail() { echo "::error::$*"; exit 1; }
login() { printf '%s' "$secret" | limited "$1" auth login --client-id made-up-id --stdin --no-verify; }
stored="present (source: keyring, length: ${#secret} bytes)"
attributes() { security find-generic-password -s stave -a client-secret | grep -E '^keychain:|"(svce|acct)"'; }

# `auth status` exits 1 when signed out.
rc=0
out="$(limited "$new" auth status 2>&1)" || rc=$?
[[ "$rc" -eq 1 && "$out" != *"source: keyring"* ]] || fail "not signed out before anything was stored (status $rc): $out"
login "$old"
out="$(limited "$old" auth status 2>&1)" || fail "the earlier build cannot read what it wrote: $out"
[[ "$out" == *"$stored"* ]] || fail "the earlier build did not use the keyring: $out"

rc=0
out="$(limited "$new" auth status 2>&1)" || rc=$?
if [[ "$rc" -eq 0 && "$out" == *"$stored"* ]]; then
  echo "SHOWN: this build reads the login the earlier build stored."
  limited "$new" auth logout
  rc=0
  out="$(limited "$new" auth status 2>&1)" || rc=$?
  [[ "$rc" -eq 1 && "$out" == *"sign in again"* ]] || fail "a missing login does not say to sign in again: $out"
  echo "SHOWN: with no stored login, it says to sign in again."
elif [[ "$rc" -gt 128 && "$(uname)" == Darwin ]]; then
  # macOS ties an item to the program that wrote it, and another program may be
  # held at a dialog. Compare where each build puts the item.
  before="$(attributes)" || fail "the earlier build's item is not there"
  security delete-generic-password -s stave -a client-secret >/dev/null
  login "$new"
  after="$(attributes)" || fail "this build wrote no item under the same service and account"
  [[ "$before" == "$after" ]] || fail "the two items differ: $before / $after"
  echo "::warning::NOT SHOWN: reading the earlier item was held for 60 seconds. Shown only: both builds use the same keychain, service and account."
else
  fail "this build did not read the stored login (status $rc): $out"
fi
