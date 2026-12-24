#!/usr/bin/env bash
# Build and package TableBricks as Linux .deb, .rpm, and Arch .pkg.tar.zst
# packages with SHA-256 checksums.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly ROOT
readonly PACKAGING_DIR="${ROOT}/packaging/linux"
readonly SOURCE_DESKTOP="${PACKAGING_DIR}/com.rselbach.tablebricks.desktop"
readonly SOURCE_METAINFO="${PACKAGING_DIR}/com.rselbach.tablebricks.metainfo.xml"
readonly SOURCE_ICON="${PACKAGING_DIR}/com.rselbach.tablebricks.png"
readonly SOURCE_SPEC="${PACKAGING_DIR}/tablebricks.spec"
readonly DEFAULT_OUT_DIR="${ROOT}/build"
readonly PACKAGE_NAME="tablebricks"
readonly MAINTAINER="Roberto Selbach <rselbach@rselbach.com>"
readonly HOMEPAGE="https://github.com/rselbach/TableBricks"

WORK_DIR=""

usage() {
  cat >&2 <<EOF
usage: $0 [--version X.Y.Z] [--release N] [--binary PATH] [--format all|deb|rpm|arch] [--out-dir DIR]
EOF
  exit 2
}

die() {
  echo "error: $*" >&2
  exit 1
}

cleanup() {
  local status=$?
  if [[ -n "${WORK_DIR}" ]]; then
    rm -rf "${WORK_DIR}" || true
  fi
  exit "${status}"
}

require_tools() {
  local format="$1"
  local need_cargo="$2"
  local tools=(du install sha256sum uname)
  if [[ "${need_cargo}" == "1" ]]; then
    tools+=(cargo)
  fi
  if [[ "${format}" == "all" || "${format}" == "deb" ]]; then
    tools+=(dpkg-deb dpkg-shlibdeps)
  fi
  if [[ "${format}" == "all" || "${format}" == "rpm" ]]; then
    tools+=(rpm rpmbuild)
  fi
  if [[ "${format}" == "all" || "${format}" == "arch" ]]; then
    tools+=(bsdtar date zstd)
  fi

  local tool
  for tool in "${tools[@]}"; do
    if ! command -v "${tool}" >/dev/null; then
      die "required command '${tool}' not found"
    fi
  done
}

resolve_version() {
  local raw="$1"
  if [[ -z "${raw}" ]]; then
    raw="$(awk -F'"' '/^version = / { print $2; exit }' "${ROOT}/Cargo.toml")"
  fi
  raw="${raw#v}"
  if [[ ! "${raw}" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    die "version '${raw}' must match X.Y.Z or X.Y.Z-prerelease"
  fi
  echo "${raw}"
}

normalize_pkg_version() {
  local version="$1"
  if [[ "${version}" == *-* ]]; then
    local base="${version%%-*}"
    local pre="${version#*-}"
    pre="${pre//-/.}"
    echo "${base}~${pre}"
  else
    echo "${version}"
  fi
}

normalize_arch_pkg_version() {
  local version="$1"
  if [[ "${version}" == *-* ]]; then
    local base="${version%%-*}"
    local pre="${version#*-}"
    pre="${pre//-/.}"
    echo "${base}_${pre}"
  else
    echo "${version}"
  fi
}

detect_arches() {
  local machine
  machine="$(uname -m)"
  case "${machine}" in
    x86_64)
      echo "amd64 x86_64"
      ;;
    aarch64 | arm64)
      echo "arm64 aarch64"
      ;;
    *)
      die "unsupported Linux architecture '${machine}'"
      ;;
  esac
}

resolve_target_dir() {
  if [[ -z "${CARGO_TARGET_DIR:-}" ]]; then
    echo "${ROOT}/target"
  elif [[ "${CARGO_TARGET_DIR}" == /* ]]; then
    echo "${CARGO_TARGET_DIR}"
  else
    echo "${PWD}/${CARGO_TARGET_DIR}"
  fi
}

build_binary() {
  local version="$1"
  local target_dir="$2"
  (
    cd "${ROOT}"
    TABLEBRICKS_VERSION="${version}" cargo build \
      --locked \
      --manifest-path "${ROOT}/Cargo.toml" \
      --target-dir "${target_dir}" \
      --release \
      -p tb-app
  )
}

stage_tree() {
  local binary_path="$1"
  local stage_dir="$2"

  install -d -m 0755 \
    "${stage_dir}" \
    "${stage_dir}/usr" \
    "${stage_dir}/usr/bin" \
    "${stage_dir}/usr/share" \
    "${stage_dir}/usr/share/applications" \
    "${stage_dir}/usr/share/icons" \
    "${stage_dir}/usr/share/icons/hicolor" \
    "${stage_dir}/usr/share/icons/hicolor/512x512" \
    "${stage_dir}/usr/share/icons/hicolor/512x512/apps" \
    "${stage_dir}/usr/share/metainfo"

  install -m 0755 "${binary_path}" "${stage_dir}/usr/bin/${PACKAGE_NAME}"
  install -m 0644 "${SOURCE_DESKTOP}" \
    "${stage_dir}/usr/share/applications/com.rselbach.tablebricks.desktop"
  install -m 0644 "${SOURCE_ICON}" \
    "${stage_dir}/usr/share/icons/hicolor/512x512/apps/com.rselbach.tablebricks.png"
  install -m 0644 "${SOURCE_METAINFO}" \
    "${stage_dir}/usr/share/metainfo/com.rselbach.tablebricks.metainfo.xml"
}

detect_deb_depends() {
  local binary_path="$1"
  local shlib_dir="${WORK_DIR}/shlibdeps"
  local deps_out="${shlib_dir}/deps.out"
  install -d "${shlib_dir}/debian"
  cat >"${shlib_dir}/debian/control" <<EOF
Source: ${PACKAGE_NAME}

Package: ${PACKAGE_NAME}
Architecture: any
EOF

  (
    cd "${shlib_dir}"
    dpkg-shlibdeps -O "${binary_path}" >"${deps_out}"
  ) || die "dpkg-shlibdeps failed for ${binary_path}"

  local deps
  deps="$(sed -n 's/^shlibs:Depends=//p' "${deps_out}" | head -n 1)"
  [[ -n "${deps}" ]] \
    || die "dpkg-shlibdeps emitted no shlibs:Depends for ${binary_path}"
  echo "${deps}"
}

write_checksum() {
  local artifact_path="$1"
  local dir_name
  local base_name
  dir_name="$(dirname "${artifact_path}")"
  base_name="$(basename "${artifact_path}")"
  (
    cd "${dir_name}"
    sha256sum "${base_name}" >"${base_name}.sha256"
    sha256sum -c "${base_name}.sha256" >/dev/null
  )
}

build_deb() {
  local stage_dir="$1"
  local pkg_version="$2"
  local deb_arch="$3"
  local out_dir="$4"

  local deb_root="${WORK_DIR}/deb-root"
  cp -a "${stage_dir}" "${deb_root}"
  install -d -m 0755 "${deb_root}/DEBIAN"
  find "${deb_root}" -type d -exec chmod 0755 {} +

  local installed_size
  installed_size="$(du -sk "${stage_dir}" | awk '{ print $1 }')"

  local depends
  depends="$(detect_deb_depends "${deb_root}/usr/bin/${PACKAGE_NAME}")"

  cat >"${deb_root}/DEBIAN/control" <<EOF
Package: ${PACKAGE_NAME}
Version: ${pkg_version}
Section: database
Priority: optional
Architecture: ${deb_arch}
Installed-Size: ${installed_size}
Maintainer: ${MAINTAINER}
Homepage: ${HOMEPAGE}
Depends: ${depends}
Recommends: libxkbcommon0, libwayland-client0, libx11-6, libvulkan1, libfontconfig1, xdg-utils
Description: Native SQL client for PostgreSQL, MySQL, and SQLite
 TableBricks is a fast, native desktop SQL client for inspecting schemas,
 browsing and editing table data, and running queries against PostgreSQL,
 MySQL, and SQLite databases.
EOF
  chmod 0644 "${deb_root}/DEBIAN/control"

  local deb_path="${out_dir}/${PACKAGE_NAME}_${pkg_version}_${deb_arch}.deb"
  rm -f "${deb_path}" "${deb_path}.sha256"
  dpkg-deb --root-owner-group -Zzstd -z9 --build "${deb_root}" "${deb_path}" >/dev/null

  dpkg-deb --info "${deb_path}" >/dev/null
  local deb_contents
  deb_contents="$(dpkg-deb --contents "${deb_path}")"
  grep -q "./usr/bin/${PACKAGE_NAME}$" <<<"${deb_contents}" \
    || die "missing /usr/bin/${PACKAGE_NAME} in ${deb_path}"
  write_checksum "${deb_path}"
  echo "built ${deb_path}"
}

build_rpm() {
  local stage_dir="$1"
  local pkg_version="$2"
  local pkg_release="$3"
  local rpm_arch="$4"
  local out_dir="$5"

  local rpm_topdir="${WORK_DIR}/rpmbuild"
  install -d \
    "${rpm_topdir}/BUILD" \
    "${rpm_topdir}/BUILDROOT" \
    "${rpm_topdir}/RPMS" \
    "${rpm_topdir}/SOURCES" \
    "${rpm_topdir}/SPECS" \
    "${rpm_topdir}/SRPMS"

  rpmbuild -bb \
    --quiet \
    --target "${rpm_arch}" \
    --define "_topdir ${rpm_topdir}" \
    --define "_binary_payload w6T0.zstdio" \
    --define "pkg_version ${pkg_version}" \
    --define "pkg_release ${pkg_release}" \
    --define "stage_dir ${stage_dir}" \
    "${SOURCE_SPEC}"

  local built_rpm
  built_rpm="$(find "${rpm_topdir}/RPMS" -type f -name '*.rpm' | head -n 1)"
  [[ -n "${built_rpm}" && -f "${built_rpm}" ]] \
    || die "rpmbuild did not produce an .rpm artifact"

  local rpm_path="${out_dir}/${PACKAGE_NAME}-${pkg_version}-${pkg_release}.${rpm_arch}.rpm"
  rm -f "${rpm_path}" "${rpm_path}.sha256"
  install -m 0644 "${built_rpm}" "${rpm_path}"

  rpm -qip "${rpm_path}" >/dev/null
  local rpm_contents
  rpm_contents="$(rpm -qlp "${rpm_path}")"
  grep -q "^/usr/bin/${PACKAGE_NAME}$" <<<"${rpm_contents}" \
    || die "missing /usr/bin/${PACKAGE_NAME} in ${rpm_path}"
  write_checksum "${rpm_path}"
  echo "built ${rpm_path}"
}

build_arch() {
  local stage_dir="$1"
  local arch_pkg_version="$2"
  local pkg_release="$3"
  local arch_arch="$4"
  local out_dir="$5"

  local arch_root="${WORK_DIR}/arch-root"
  cp -a "${stage_dir}" "${arch_root}"
  find "${arch_root}" -type d -exec chmod 0755 {} +

  local installed_bytes
  installed_bytes="$(du -sb "${arch_root}" | awk '{ print $1 }')"
  local build_date
  build_date="$(date -u +%s)"

  cat >"${arch_root}/.PKGINFO" <<EOF
pkgname = ${PACKAGE_NAME}
pkgver = ${arch_pkg_version}-${pkg_release}
pkgdesc = Native SQL client for PostgreSQL, MySQL, and SQLite
url = ${HOMEPAGE}
builddate = ${build_date}
packager = ${MAINTAINER}
size = ${installed_bytes}
arch = ${arch_arch}
license = MIT
depend = glibc
depend = gcc-libs
depend = libxkbcommon
optdepend = wayland: Wayland display support
optdepend = libx11: X11 display support
optdepend = vulkan-icd-loader: Vulkan hardware rendering
optdepend = fontconfig: system font discovery
optdepend = xdg-utils: opening external links
EOF
  chmod 0644 "${arch_root}/.PKGINFO"

  local arch_name="${PACKAGE_NAME}-${arch_pkg_version}-${pkg_release}"
  local arch_path="${out_dir}/${arch_name}-${arch_arch}.pkg.tar.zst"
  rm -f "${arch_path}" "${arch_path}.sha256"

  local mtree_opts='!all,use-set,type,uid,gid,mode,time,size,md5,sha256,link'
  (
    cd "${arch_root}"
    LC_ALL=C bsdtar \
      --uid 0 \
      --gid 0 \
      --uname root \
      --gname root \
      -czf .MTREE \
      --format=mtree \
      --options="${mtree_opts}" \
      --exclude=.MTREE \
      .PKGINFO usr
    LC_ALL=C bsdtar \
      --uid 0 \
      --gid 0 \
      --uname root \
      --gname root \
      -cf - \
      .MTREE .PKGINFO usr \
      | zstd -q -z -T0 -9 -o "${arch_path}"
  )

  zstd -tq "${arch_path}" || die "invalid zstd archive: ${arch_path}"
  local arch_contents
  arch_contents="$(bsdtar -tf "${arch_path}")"
  local first_two
  first_two="$(head -n 2 <<<"${arch_contents}")"
  [[ "${first_two}" == $'.MTREE\n.PKGINFO' ]] \
    || die "unexpected metadata order in ${arch_path}"
  grep -q "^usr/bin/${PACKAGE_NAME}$" <<<"${arch_contents}" \
    || die "missing /usr/bin/${PACKAGE_NAME} in ${arch_path}"
  write_checksum "${arch_path}"
  echo "built ${arch_path}"
}

main() {
  local version_arg=""
  local release_arg="1"
  local binary_override=""
  local format="all"
  local out_dir="${DEFAULT_OUT_DIR}"

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --version)
        [[ $# -ge 2 ]] || usage
        version_arg="$2"
        shift
        ;;
      --release)
        [[ $# -ge 2 ]] || usage
        release_arg="$2"
        shift
        ;;
      --binary)
        [[ $# -ge 2 ]] || usage
        binary_override="$2"
        shift
        ;;
      --format)
        [[ $# -ge 2 ]] || usage
        format="$2"
        shift
        ;;
      --out-dir)
        [[ $# -ge 2 ]] || usage
        out_dir="$2"
        shift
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

  case "${format}" in
    all | deb | rpm | arch) ;;
    *)
      die "unsupported format '${format}' (expected all, deb, rpm, or arch)"
      ;;
  esac

  if [[ ! "${release_arg}" =~ ^[0-9]+$ ]]; then
    die "release '${release_arg}' must be numeric"
  fi

  local need_cargo="1"
  if [[ -n "${binary_override}" ]]; then
    need_cargo="0"
  fi
  require_tools "${format}" "${need_cargo}"

  local version
  version="$(resolve_version "${version_arg}")"
  local pkg_version
  pkg_version="$(normalize_pkg_version "${version}")"
  local arch_pkg_version
  arch_pkg_version="$(normalize_arch_pkg_version "${version}")"

  local arches
  arches="$(detect_arches)"
  local deb_arch="${arches%% *}"
  local rpm_arch="${arches##* }"

  local req_file
  for req_file in "${SOURCE_DESKTOP}" "${SOURCE_METAINFO}" "${SOURCE_ICON}" "${SOURCE_SPEC}"; do
    [[ -f "${req_file}" ]] || die "missing packaging asset ${req_file}"
  done

  local binary_path
  if [[ -n "${binary_override}" ]]; then
    binary_path="${binary_override}"
  else
    local target_dir
    target_dir="$(resolve_target_dir)"
    build_binary "${version}" "${target_dir}"
    binary_path="${target_dir}/release/tb-app"
  fi
  [[ -f "${binary_path}" ]] || die "binary not found: ${binary_path}"

  trap cleanup EXIT
  WORK_DIR="$(mktemp -d)"
  WORK_DIR="$(cd "${WORK_DIR}" && pwd)"

  local stage_dir="${WORK_DIR}/stage"
  stage_tree "${binary_path}" "${stage_dir}"
  install -d "${out_dir}"
  out_dir="$(cd "${out_dir}" && pwd)"

  if [[ "${format}" == "all" ]]; then
    local deb_pid rpm_pid arch_pid
    local deb_status=0 rpm_status=0 arch_status=0
    build_deb "${stage_dir}" "${pkg_version}" "${deb_arch}" "${out_dir}" &
    deb_pid=$!
    build_rpm "${stage_dir}" "${pkg_version}" "${release_arg}" "${rpm_arch}" "${out_dir}" &
    rpm_pid=$!
    build_arch "${stage_dir}" "${arch_pkg_version}" "${release_arg}" "${rpm_arch}" "${out_dir}" &
    arch_pid=$!

    wait "${deb_pid}" || deb_status=$?
    wait "${rpm_pid}" || rpm_status=$?
    wait "${arch_pid}" || arch_status=$?
    if (( deb_status != 0 )); then
      exit "${deb_status}"
    fi
    if (( rpm_status != 0 )); then
      exit "${rpm_status}"
    fi
    if (( arch_status != 0 )); then
      exit "${arch_status}"
    fi
  elif [[ "${format}" == "deb" ]]; then
    build_deb "${stage_dir}" "${pkg_version}" "${deb_arch}" "${out_dir}"
  elif [[ "${format}" == "rpm" ]]; then
    build_rpm "${stage_dir}" "${pkg_version}" "${release_arg}" "${rpm_arch}" "${out_dir}"
  else
    build_arch "${stage_dir}" "${arch_pkg_version}" "${release_arg}" "${rpm_arch}" "${out_dir}"
  fi
}

main "$@"
