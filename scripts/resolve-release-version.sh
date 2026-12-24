#!/usr/bin/env bash
# Resolve and validate TableBricks release version metadata for GitHub Actions.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT

usage() {
  echo "usage: $0 [--github-output]" >&2
  exit 2
}

main() {
  local write_github_output="0"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --github-output)
        write_github_output="1"
        ;;
      -h | --help)
        usage
        ;;
      *)
        usage
        ;;
    esac
    shift
  done

  local version=""
  if [[ "${EVENT_NAME:-}" == "push" || "${REF_TYPE:-}" == "tag" ]]; then
    local tag_version="${REF_NAME:-}"
    tag_version="${tag_version#v}"
    if [[ -n "${INPUT_VERSION:-}" && "${INPUT_VERSION#v}" != "${tag_version}" ]]; then
      echo "::error::input version '${INPUT_VERSION}' does not match tag '${REF_NAME:-}'" >&2
      exit 1
    fi
    version="${tag_version}"
  elif [[ -n "${INPUT_VERSION:-}" ]]; then
    version="${INPUT_VERSION#v}"
  else
    version="$(awk -F'"' '/^version = / { print $2; exit }' "${ROOT}/Cargo.toml")"
  fi

  if [[ ! "${version}" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    echo "::error::invalid release version '${version}' (expected X.Y.Z or X.Y.Z-prerelease)" >&2
    exit 1
  fi

  local prerelease="false"
  local linux_pkg_version="${version}"
  local arch_pkg_version="${version}"
  if [[ "${version}" == *-* ]]; then
    prerelease="true"
    local base="${version%%-*}"
    local pre="${version#*-}"
    pre="${pre//-/.}"
    linux_pkg_version="${base}~${pre}"
    arch_pkg_version="${base}_${pre}"
  fi

  if [[ "${write_github_output}" == "1" ]]; then
    if [[ -z "${GITHUB_OUTPUT:-}" ]]; then
      echo "error: GITHUB_OUTPUT is not set" >&2
      exit 1
    fi
    {
      printf 'version=%s\n' "${version}"
      printf 'linux_pkg_version=%s\n' "${linux_pkg_version}"
      printf 'arch_pkg_version=%s\n' "${arch_pkg_version}"
      printf 'prerelease=%s\n' "${prerelease}"
    } >>"${GITHUB_OUTPUT}"
  else
    printf 'version=%s\n' "${version}"
    printf 'linux_pkg_version=%s\n' "${linux_pkg_version}"
    printf 'arch_pkg_version=%s\n' "${arch_pkg_version}"
    printf 'prerelease=%s\n' "${prerelease}"
  fi
}

main "$@"
