#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2024-2026 Temps Contributors
# SPDX-License-Identifier: MIT OR Apache-2.0

# Run the simulated edge benchmark (ADR-119) for every latency profile and
# print one Markdown report. Extra arguments go to each run, for example:
#
#   tools/edge-bench/run.sh --iterations 30
#
# No privileges, no network, no Docker: everything runs in one process on
# loopback. See README.md for what the simulation does and does not show.

set -euo pipefail

cd "$(dirname "$0")/../.."

profiles=(us-east us-west asia same-distance)

cargo build --release -p temps-node-agent --example edge_bench

for profile in "${profiles[@]}"; do
  cargo run --quiet --release -p temps-node-agent --example edge_bench -- \
    --profile "$profile" "$@"
done
