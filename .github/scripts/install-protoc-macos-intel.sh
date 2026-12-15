#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

version="36.2"
archive="protoc-${version}-osx-x86_64.zip"
# Digest source: https://api.github.com/repos/protocolbuffers/protobuf/releases/tags/v36.2
sha256="228cc7add4616cc14ca5e80dee83209d44449a7aee95a914ae748fa374efb078"

if [[ "$(uname -s)" != "Darwin" || "$(uname -m)" != "x86_64" ]]; then
    echo "This script requires Intel macOS." >&2
    exit 1
fi

install_dir="$(mktemp -d "${RUNNER_TEMP:?}/protoc.XXXXXX")"

curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location \
    --connect-timeout 30 --max-time 120 \
    --output "${install_dir}/${archive}" \
    "https://github.com/protocolbuffers/protobuf/releases/download/v${version}/${archive}"

printf '%s  %s\n' "$sha256" "${install_dir}/${archive}" |
    shasum -a 256 -c -

unzip -q "${install_dir}/${archive}" -d "$install_dir"

"${install_dir}/bin/protoc" --version

printf '%s\n' "${install_dir}/bin" >> "${GITHUB_PATH:?}"
