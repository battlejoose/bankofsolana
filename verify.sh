#!/usr/bin/env bash
# Read-only verification: no keypair, transaction submission or deployment.
set -euo pipefail
cd "$(dirname "$0")"
id=F4nzhG7BwcRgqc4ZrGc1sEREcQWQpwR3CNBsV5GEkbB1
image=solanafoundation/solana-verifiable-build@sha256:f71be5ca7620b7e40933b7f1294fa44e01d08c1fc5ba1f375a2478f5a01580d3
# Built as SBPF v3 with platform tools v1.58, with the mainnet feature.
solana-verify build "$PWD" --library-name paperacid --base-image "$image" --arch v3 '--cargo-build-sbf-args=--tools-version v1.58' -- --features mainnet
local_hash=$(solana-verify get-executable-hash target/deploy/paperacid.so)
chain_hash=$(solana-verify get-program-hash -u "${VERIFICATION_RPC_URL:-https://api.mainnet-beta.solana.com}" "$id")
printf 'Local: %s\nChain: %s\n' "$local_hash" "$chain_hash"
test "$local_hash" = "$chain_hash" || { echo 'HASH MISMATCH: not verified.' >&2; exit 1; }
printf '%s matches the current mainnet executable.\n' "$id"
