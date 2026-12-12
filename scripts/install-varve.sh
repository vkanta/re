#!/usr/bin/env bash
# Install varve the verified way, then the layer pinned by ./varve.toml, into a
# job-local root. Adapted from warte's scripts/install-varve.sh.
#
#   VARVE_VERSION=v0.47.0 VARVE_ROOT=$RUNNER_TEMP/varve \
#     VARVE_INSTALL_DIR=$RUNNER_TEMP/varve/bin bash scripts/install-varve.sh
#
# The release's SHA256SUMS.txt is cosign-verified against varve's release
# workflow identity BEFORE install.sh is checked against it and run.
# VARVE_ROOT and VARVE_INSTALL_DIR are required: ~/.varve is shared between
# jobs and repositories on a persistent runner, and another repository's newer
# layer leaves an anti-rollback mark that refuses this pin.
#
# Needs: curl, cosign, sha256sum or shasum. VARVE_VERSION pins the varve
# binary; the layer in varve.toml pins the tools.
set -euo pipefail

: "${VARVE_VERSION:?set VARVE_VERSION to a release tag}"
: "${VARVE_ROOT:?set VARVE_ROOT to a job-local directory}"
: "${VARVE_INSTALL_DIR:?set VARVE_INSTALL_DIR to a job-local directory}"
export VARVE_VERSION VARVE_ROOT VARVE_INSTALL_DIR

B="https://github.com/pulseengine/varve/releases/download/${VARVE_VERSION}"
W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
(
  cd "$W"
  curl -fsSL --retry 3 -O "$B/install.sh"
  curl -fsSL --retry 3 -O "$B/SHA256SUMS.txt"
  curl -fsSL --retry 3 -O "$B/SHA256SUMS.txt.cosign.bundle"
  cosign verify-blob \
    --bundle SHA256SUMS.txt.cosign.bundle \
    --certificate-identity-regexp '^https://github\.com/pulseengine/varve/\.github/workflows/release\.yml@' \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    SHA256SUMS.txt
  if command -v sha256sum >/dev/null; then
    grep ' \./install\.sh$' SHA256SUMS.txt | sha256sum -c -
  else
    grep ' \./install\.sh$' SHA256SUMS.txt | shasum -a 256 -c -
  fi
  sh install.sh --version "$VARVE_VERSION"
)

"$VARVE_INSTALL_DIR/varve" --version
# Installing the varve binary is not installing the layer.
"$VARVE_INSTALL_DIR/varve" install
# A runner may carry its own copies of layer tools (warte, zwinger) on PATH.
# The layer's shims go first, so a bare tool name runs the pinned binary and
# `varve verify` finds no shadowing (REQ-SHADOW-001).
"$VARVE_INSTALL_DIR/varve" shim install
export PATH="$VARVE_ROOT/shims:$VARVE_INSTALL_DIR:$PATH"
"$VARVE_INSTALL_DIR/varve" verify
if [ -n "${GITHUB_PATH:-}" ]; then
  # GITHUB_PATH prepends in order, so the line written last comes first.
  echo "$VARVE_INSTALL_DIR" >> "$GITHUB_PATH"
  echo "$VARVE_ROOT/shims" >> "$GITHUB_PATH"
fi
