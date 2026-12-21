#!/usr/bin/env bash
# Run on a disposable native host with no OPAAL installation.
set -euo pipefail

if [ "$#" -ne 4 ]; then
    echo "usage: $0 MANAGER PLATFORM ARTIFACT_DIRECTORY EVIDENCE_DIRECTORY" >&2
    exit 2
fi
manager=$1
platform=$2
artifacts=$(cd -- "$3" && pwd -P)
evidence=$4
source=$(git rev-parse HEAD)
version=$(python3 -c 'from ci.package_release import VERSION; print(VERSION)')
archive="$artifacts/opaal-v$version-$platform.tar.gz"
fixtures="$artifacts/opaal-v$version-controlled-native-tools.tar.gz"

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

# Admit both archives before the first native package mutation.
archive_digest=$(python3 - "$archive" "$fixtures" "$scratch" "$source" "$platform" "$evidence" <<'PY'
import sys
from pathlib import Path

from ci.package_release import ROOT, VERSION
from ci.qualify_data_processing import require, unpack
from ci.qualify_installed_package import check_source, unpack_fixtures

archive, fixtures, scratch, source, target, evidence = sys.argv[1:]
scratch = Path(scratch).resolve()
check_source(source, target, Path(evidence))
require(not scratch.is_relative_to(ROOT), "archive extraction must be outside the checkout")
_, manifest = unpack(Path(archive), scratch, kind="binaries", version=VERSION, source=source, platform=target)
unpack_fixtures(Path(fixtures), scratch, source)
print(manifest["sha256"])
PY
)

mkdir -- "$evidence"
evidence=$(cd -- "$evidence" && pwd -P)
payload="$scratch/opaal-v$version-$platform"

check_absent() {
    for name in opaal opaal-language-server; do
        if [ -e "$bin_directory/$name" ] || [ -L "$bin_directory/$name" ]; then
            echo "expected no executable at $bin_directory/$name" >&2
            return 1
        fi
    done
}

replay() {
    local args=(
        python3 ci/qualify_installed_package.py
        --archive "$archive" --fixtures "$fixtures" --expected-source "$source" --platform "$platform"
        --manager "$manager" --package "$package" --bin-directory "$bin_directory" --output "$1"
    )
    if [ "$manager" = dnf ]; then
        runuser -u "$qualifier_user" -- env \
            "HOME=$scratch/qualifier-home" "PATH=$PATH" \
            GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory "GIT_CONFIG_VALUE_0=$(pwd -P)" \
            "${args[@]}"
    else
        "${args[@]}"
    fi
}

qualify_installation() {
    PATH="$bin_directory:$PATH" replay "$evidence/installed"
    mkdir "$scratch/shadow"
    ln -s "$bin_directory/opaal-language-server" "$scratch/shadow/opaal-language-server"
    local shadow_output="$scratch/shadow-replay"
    if [ "$manager" = dnf ]; then
        shadow_output="$scratch/qualifier-home/shadow-replay"
    fi
    if PATH="$scratch/shadow:$bin_directory:$PATH" replay "$shadow_output" \
        > "$evidence/shadowed-path.log" 2>&1; then
        echo "package qualification accepted a shadowed server path" >&2
        return 1
    fi
    grep -F "instead of the manager's $bin_directory/opaal-language-server" "$evidence/shadowed-path.log"
}

stage_apt() (
    bin_directory=/usr/bin
    package=opaal
    revision="$version-0~candidate1"
    case "$platform:$(dpkg --print-architecture)" in
        linux-x86_64:amd64) arch=amd64 ;;
        linux-arm64:arm64) arch=arm64 ;;
        *) echo "unexpected APT architecture" >&2; exit 2 ;;
    esac
    check_absent
    test "$(dpkg-query -W -f='${db:Status-Status}' "$package" 2>/dev/null || true)" != installed
    export LC_ALL=C.UTF-8
    cat /etc/os-release
    apt-get --version
    aptly version
    # The APT sandbox reads the repository and public key with its own UID.
    chmod 0755 "$scratch"
    export GNUPGHOME="$scratch/gnupg"
    mkdir -m 0700 "$GNUPGHOME"
    trap 'gpgconf --homedir "$GNUPGHOME" --kill gpg-agent' EXIT
    gpg --batch --passphrase '' --quick-generate-key 'OPAAL APT Staging <staging@example.invalid>' rsa2048 sign 1d
    fingerprint=$(gpg --batch --with-colons --list-keys | awk -F: '$1=="fpr" {print $10; exit}')
    gpg --batch --export "$fingerprint" > "$scratch/apt-stage.gpg"

    mkdir -p "$scratch/deb/DEBIAN" "$scratch/deb/usr/bin" "$scratch/deb/usr/share/doc/opaal"
    install -m 0755 "$payload/opaal" "$payload/opaal-language-server" "$scratch/deb/usr/bin/"
    install -m 0644 "$payload/LICENSE" "$scratch/deb/usr/share/doc/opaal/copyright"
    cat > "$scratch/deb/DEBIAN/control" <<EOF
Package: opaal
Version: $revision
Architecture: $arch
Maintainer: OPAAL <staging@example.invalid>
Depends: libc6 (>= 2.35)
Description: OPAAL command-line client and language server
EOF
    deb="$scratch/opaal_${revision}_$arch.deb"
    dpkg-deb --root-owner-group --build "$scratch/deb" "$deb"
    printf '{"rootDir":"%s","architectures":["%s"]}\n' "$scratch/store" "$arch" > "$scratch/aptly.json"
    aptly_stage() { aptly -config="$scratch/aptly.json" "$@"; }
    aptly_stage repo create -distribution=stable -component=main opaal-stage
    aptly_stage repo add opaal-stage "$deb"
    aptly_stage snapshot create candidate from repo opaal-stage
    aptly_stage publish snapshot -batch -acquire-by-hash -gpg-key="$fingerprint" -origin=OPAAL-Stage candidate apt
    repository="$scratch/store/public/apt"
    gpgv --keyring "$scratch/apt-stage.gpg" "$repository/dists/stable/InRelease"
    sha256sum "$deb" "$repository/dists/stable/InRelease" > "$evidence/apt-sha256.txt"
    printf '%s\n' "$fingerprint" > "$evidence/apt-fingerprint.txt"
    cat > "$scratch/opaal.sources" <<EOF
Types: deb
URIs: file:$repository
Suites: stable
Components: main
Architectures: $arch
Signed-By: $scratch/apt-stage.gpg
Valid-Until-Max: 2592000
EOF
    mkdir "$scratch/lists"
    apt_options=(-o "Dir::Etc::sourcelist=$scratch/opaal.sources" -o Dir::Etc::sourceparts=-
                 -o "Dir::State::Lists=$scratch/lists")
    sudo apt-get "${apt_options[@]}" --error-on=any update
    apt-cache "${apt_options[@]}" policy "$package" | tee "$evidence/apt-policy.txt"
    grep -Fq "Candidate: $revision" "$evidence/apt-policy.txt"
    grep -Fq "file:$repository stable/main $arch Packages" "$evidence/apt-policy.txt"

    sudo apt-get "${apt_options[@]}" -y --no-install-recommends install "$package=$revision"
    test "$(dpkg-query -W -f='${Version}' "$package")" = "$revision"
    cmp "$payload/LICENSE" /usr/share/doc/opaal/copyright
    qualify_installation
    sudo apt-get "${apt_options[@]}" -y remove "$package"
    check_absent
)

stage_brew() {
    export HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1
    export HOMEBREW_CACHE="$scratch/cache" HOMEBREW_LOGS="$scratch/logs"
    export XDG_CONFIG_HOME="$scratch/config" GIT_TERMINAL_PROMPT=0
    tap=opaal-staging/opaal
    package="$tap/opaal"
    prefix=$(brew --prefix)
    bin_directory="$prefix/bin"
    tap_path=$(brew --repository "$tap")
    check_absent
    test ! -e "$tap_path"
    test ! -e "$(brew --cellar)/opaal"
    brew --version

    archive_url=$(python3 -c 'from pathlib import Path; import sys; print(Path(sys.argv[1]).as_uri())' "$archive")
    formula="$scratch/opaal.rb"
    cat > "$formula" <<EOF
class Opaal < Formula
  desc "Operational programming and automation language"
  homepage "https://github.com/ajhahnde/opaal"
  url "$archive_url"
  version "$version"
  sha256 "$archive_digest"
  license "MPL-2.0"
  revision 1

  def install
    bin.install "opaal", "opaal-language-server"
    pkgshare.install "LICENSE"
  end
end
EOF
    # A tap is a Git repository. This history belongs to the disposable test fixture.
    git init --quiet --bare --initial-branch=main "$scratch/homebrew-opaal.git"
    {
        printf 'commit refs/heads/main\ncommitter Package Fixture <stage@example.invalid> 1 +0000\ndata 13\nOPAAL staging\n'
        printf 'M 100644 inline Formula/opaal.rb\ndata %d\n' "$(wc -c < "$formula")"
        cat "$formula"
        printf '\ndone\n'
    } | git --git-dir="$scratch/homebrew-opaal.git" fast-import --quiet
    brew tap "$tap" "file://$scratch/homebrew-opaal.git"
    brew trust --formula "$package"
    git -C "$tap_path" rev-parse HEAD > "$evidence/brew-tap-source.txt"
    brew install --formula "$package"
    test "$(brew list --versions "$package" | awk 'NF == 2 {print $2}')" = "${version}_1"
    cmp "$payload/LICENSE" "$prefix/opt/opaal/share/opaal/LICENSE"
    if [ "$platform" = macos-arm64 ]; then
        codesign --verify --strict "$bin_directory/opaal"
        codesign --verify --strict "$bin_directory/opaal-language-server"
    fi
    qualify_installation
    brew uninstall --formula "$package"
    check_absent
    brew untap "$tap"
    test ! -e "$tap_path"
}

stage_dnf() {
    bin_directory=/usr/bin
    package=opaal
    revision="$version-1"
    case "$platform:$(uname -m)" in
        linux-x86_64:x86_64) rpm_arch=x86_64 ;;
        linux-arm64:aarch64) rpm_arch=aarch64 ;;
        *) echo "unexpected DNF architecture" >&2; exit 2 ;;
    esac
    check_absent
    if rpm -q "$package" >/dev/null 2>&1; then
        echo "candidate RPM was already installed" >&2
        return 1
    fi
    test "$(rpm --eval '%{_arch}')" = "$rpm_arch"
    export LC_ALL=C.UTF-8
    cat /etc/os-release
    dnf --version
    rpm --version
    rpmbuild --version
    createrepo_c --version

    qualifier_user=opaal-qualifier
    useradd --system --create-home --home-dir "$scratch/qualifier-home" \
        --shell /sbin/nologin "$qualifier_user"
    chmod 0755 "$scratch"
    chown "$qualifier_user" "$evidence"

    topdir="$scratch/rpmbuild"
    mkdir -p "$topdir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
    spec="$topdir/SPECS/opaal.spec"
    cat > "$spec" <<EOF
# Preserve the already-qualified release binaries byte for byte.
%global debug_package %{nil}
%global __os_install_post %{nil}
Name: opaal
Version: $version
Release: 1
Summary: OPAAL command-line client and language server
License: MPL-2.0
BuildArch: $rpm_arch
Requires: glibc >= 2.35
Requires: libgcc

%description
The OPAAL command-line client and language server.

%install
install -D -m 0755 "$payload/opaal" "%{buildroot}/usr/bin/opaal"
install -D -m 0755 "$payload/opaal-language-server" "%{buildroot}/usr/bin/opaal-language-server"
install -D -m 0644 "$payload/LICENSE" "%{buildroot}/usr/share/licenses/opaal/LICENSE"

%files
%license /usr/share/licenses/opaal/LICENSE
/usr/bin/opaal
/usr/bin/opaal-language-server
EOF
    rpmbuild --define "_topdir $topdir" -bb "$spec" 2>&1 | tee "$evidence/rpmbuild.log"
    rpm_file="$topdir/RPMS/$rpm_arch/opaal-$version-1.$rpm_arch.rpm"
    test -f "$rpm_file"

    export GNUPGHOME="$scratch/gnupg"
    mkdir -m 0700 "$GNUPGHOME"
    gpg --batch --pinentry-mode loopback --passphrase '' \
        --quick-generate-key 'OPAAL DNF Staging <staging@example.invalid>' rsa2048 sign 1d
    fingerprint=$(gpg --batch --with-colons --list-keys |
        awk -F: '$1 == "fpr" { print $10; exit }')
    test -n "$fingerprint"
    # RPM key import requires an ASCII-armored public key.
    gpg --batch --armor --export "$fingerprint" > "$scratch/dnf-stage.asc"
    rpmsign --define "_gpg_name $fingerprint" --define "_gpg_path $GNUPGHOME" --addsign "$rpm_file"
    if rpm --checksig --verbose "$rpm_file" > "$evidence/dnf-rpm-before-key.txt" 2>&1; then
        echo "RPM signature was accepted before importing the staging key" >&2
        return 1
    fi
    grep -Fq NOKEY "$evidence/dnf-rpm-before-key.txt"
    rpm --import "$scratch/dnf-stage.asc"
    rpm --checksig --verbose "$rpm_file" | tee "$evidence/dnf-rpm-signature.txt"

    repository="$scratch/repository"
    mkdir "$repository"
    install -m 0644 "$rpm_file" "$repository/"
    createrepo_c --database "$repository"
    gpg --batch --armor --detach-sign --local-user "$fingerprint" \
        --output "$repository/repodata/repomd.xml.asc" "$repository/repodata/repomd.xml"
    gpg --batch --verify "$repository/repodata/repomd.xml.asc" "$repository/repodata/repomd.xml"
    mkdir "$scratch/repos.d"
    cat > "$scratch/repos.d/opaal-stage.repo" <<EOF
[opaal-stage]
name=OPAAL candidate staging
baseurl=file://$repository
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=file://$scratch/dnf-stage.asc
EOF
    cp "$scratch/repos.d/opaal-stage.repo" "$evidence/dnf-repository.repo"
    cp "$scratch/dnf-stage.asc" "$evidence/dnf-public-key.asc"
    cp "$repository/repodata/repomd.xml" "$evidence/dnf-repomd.xml"
    cp "$repository/repodata/repomd.xml.asc" "$evidence/dnf-repomd.xml.asc"
    sha256sum "$rpm_file" "$repository/repodata/repomd.xml" \
        "$repository/repodata/repomd.xml.asc" > "$evidence/dnf-sha256.txt"
    {
        cat /etc/os-release
        dnf --version
        rpm --version
        rpmbuild --version
        createrepo_c --version
        gpg --version | head -n 1
    } > "$evidence/dnf-environment.txt"

    dnf_options=(--setopt="reposdir=$scratch/repos.d" --disablerepo='*' --enablerepo=opaal-stage)
    dnf "${dnf_options[@]}" --refresh install -y --setopt=install_weak_deps=False \
        "$package-$version-1.$rpm_arch" 2>&1 | tee "$evidence/dnf-install.log"
    test "$(rpm -q --qf '%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}' "$package")" = \
        "$package-$revision.$rpm_arch"
    rpm -V "$package" > "$evidence/dnf-rpm-verify.txt"
    test ! -s "$evidence/dnf-rpm-verify.txt"
    cmp "$payload/LICENSE" /usr/share/licenses/opaal/LICENSE
    qualify_installation
    dnf "${dnf_options[@]}" remove -y "$package" 2>&1 | tee "$evidence/dnf-remove.log"
    check_absent
    if rpm -q "$package" >/dev/null 2>&1; then
        echo "DNF removal left the candidate RPM installed" >&2
        return 1
    fi
}

case "$manager" in
    apt) stage_apt ;;
    dnf) stage_dnf ;;
    brew) stage_brew ;;
    *) echo "unsupported staging manager: $manager" >&2; exit 2 ;;
esac
python3 - "$evidence/installed" <<'PY'
import json
import sys
from pathlib import Path

from ci.qualify_installed_package import project_hashes
from ci.qualify_data_processing import require

root = Path(sys.argv[1])
receipt = json.loads((root / "qualification.json").read_bytes())
require(receipt["schema"] == "opaal.package-qualification.v1", "unexpected package receipt schema")
after = project_hashes(root / receipt["project_directory"])
require(all(after.get(name) == digest for name, digest in receipt["generated_sha256"].items()),
        "package removal changed generated project bytes")
PY
