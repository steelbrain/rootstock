#!/usr/bin/env bash
# The steps of .github/workflows/release.yml. All but the last group run on any x86-64 Linux with a C compiler, rustup, jq and binutils.
#
#   release.sh version               DATE.SHORTCOMMIT of what lies here: of git's HEAD, or of the file VERSION in a release's source.
#                                    RELEASE_VERSION=0.1.0-beta.1 gives it a version that CHANGELOG.md has a section for
#   release.sh programs OUT          builds the programs and writes OUT/rootstock-VERSION-x86_64.tar.gz and -arm64.tar.gz.
#                                    With vendor/ here, as in a release's source, without the network
#   release.sh source OUT            writes OUT/rootstock-VERSION-source.tar.gz: git's HEAD, its dependencies' sources, and VERSION
#   release.sh check OUT             unpacks what lies there. Says whether anything names this machine, builds it all again from the source
#                                    file in another directory and says which files differ, runs run-user, and writes OUT/SHA256SUMS
#   release.sh try ARCHIVE HELLO     runs HELLO, a static arm64 program that says hello, with the archive's run-user on this CPU
#
#   release.sh due NOW VERSION       from `gh release list --json tagName,isPrerelease,isDraft,publishedAt`: which releases VERSION is to have
#   release.sh selftest              what `due` and `prune` choose, on listings made up for it, and how a page gets a warning
#
#   release.sh may nightly|weekly|versioned|rehearsal VERSION COMMIT
#                                    ends with 1 and says why, if `publish` would refuse that. The workflow asks before it builds anything
#
#   release.sh word COMMIT [asked]   the workflow's question right before it publishes anything, for five hours at most. With `asked`, for a run that was told to wait: is the
#                                    branch public/publish at COMMIT? For all others: is there no branch public/hold? So whoever still tests a commit
#                                    keeps even the nightly of it back by a push alone, and lets it go by deleting public/hold
#
#   release.sh publish nightly|weekly|versioned|rehearsal VERSION COMMIT DIR
#   release.sh prune                 deletes nightlies older than 14 days, but never the newest or one in .github/kept-nightlies, and nothing else
#   release.sh text VERSION          writes the page of a version that is out anew, from CHANGELOG.md and the words here
#   release.sh text TAG              puts the warning that .github/warned-builds has for a nightly or weekly at the top of its page
#   release.sh unrehearse VERSION    deletes the rehearsal
#
# The last four change GitHub's releases in those runs of the workflow alone that `ours` names. Any other run on GitHub fails, and elsewhere they say what they would do.
#
# A shell script, as it only puts other programs in a row.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
version_re='[0-9]{4}-[0-9]{2}-[0-9]{2}\.[0-9a-f]{7}'

# What is released, a program a line: the archive, the file in it, the package, --bin or --example with its name, the target.
# A monitor is written twice, as the flat file that a VMM loads and as ELF, in which the addresses of its log can be looked up.
programs='
x86_64 monitor/monitor             monitor       --bin monitor        x86_64-unknown-none
x86_64 bin/run-user                run-user      --bin run-user       x86_64-unknown-linux-musl
x86_64 bin/linux                   run-vm        --example linux      x86_64-unknown-linux-musl
arm64  monitor/monitor-arm64       monitor-arm64 --bin monitor-arm64  aarch64-unknown-none-softfloat
arm64  bin/run-user                run-user      --bin run-user       aarch64-unknown-linux-musl
'

# What can load the monitor for x86-64 today. For the README in the archive and for the release's text.
loaded_by="The QEMU of https://github.com/steelbrain/reims-vgpu loads the monitor for x86-64 and runs macOS with it. Its nightly builds for Linux have both in them, since that of 30 December 2026: https://github.com/steelbrain/reims-vgpu/releases."

die() {
  echo "release.sh: $*" >&2
  exit 1
}

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# --- What it is ---

# known FIELD: version, commit, time (of the commit, in seconds since 1970).
known() {
  local commit time
  if [[ -f $root/VERSION ]]; then
    sed -n "s/^$1: //p" "$root/VERSION"
    return
  fi
  read -r commit time < <(git -C "$root" show -s --no-show-signature --format='%H %ct' HEAD)
  case $1 in
    version) [[ -z ${RELEASE_VERSION:-} ]] || { changes "$RELEASE_VERSION" >/dev/null && echo "$RELEASE_VERSION"; return; }
      echo "$(date -u -d "@$time" +%F).${commit:0:7}" ;;
    commit) echo "$commit" ;;
    time) echo "$time" ;;
  esac
}

is_version() {
  [[ $1 =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-z]+\.[0-9]+(\.[1-9][0-9]*)?)?$ ]]
}

# changes VERSION: what CHANGELOG.md has below that version's own line, `## VERSION`, with or without a date behind it.
changes() {
  is_version "$1" || die "\"$1\" is no version such as 0.1.0-beta.1, or 0.1.0-beta.1.1 for a mend of it"
  awk -v version="$1" '
    /^## / { name = $2; gsub(/[][v]/, "", name); ours = name == version; next }
    ours { print; if (NF) some = 1 }
    END { exit !some }' "$root/CHANGELOG.md" || die "CHANGELOG.md has nothing on $1"
}

version_file() {
  echo "version: $(known version)"
  echo "commit: $(known commit)"
  echo "time: $(known time)"
  echo "compiler: $(cd "$root" && rustc --version)"
}

# pack DIR FILE: the same bytes for the same content, whoever packs it and when.
pack() {
  tar -C "$(dirname "$1")" --sort=name --owner=0 --group=0 --numeric-owner --mode=u=rwX,go=rX --mtime="@$(known time)" --format=gnu -cf - "$(basename "$1")" |
    gzip -9n >"$2"
}

# --- Building ---

# The dependencies' sources lie in the same place in both builds, as that is what debug information calls them.
vendored() {
  [[ ! -d $root/vendor ]] || return 0
  trap 'rm -rf "$scratch" "$root/vendor"' EXIT
  (cd "$root" && cargo vendor -q --locked --versioned-dirs vendor >/dev/null)
}

# cargo without what the user or the machine has set, and without the paths of this machine in what it makes.
# trim-paths and not a flag of rustc's: made-of takes the flags into the number by which a translation file is known.
in_tree() {
  local sources=(--locked --offline --config 'source.crates-io.replace-with="vendored"' --config "source.vendored.directory=\"$root/vendor\"")
  (cd "$root" && env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_BUILD_RUSTFLAGS -u CARGO_BUILD_TARGET \
    RUSTC_WRAPPER='' CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$scratch/target" \
    ROOTSTOCK_VERSION="$(known version)" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_TARGET_AARCH64_UNKNOWN_NONE_SOFTFLOAT_LINKER="$scratch/link-twice" \
    cargo "$1" "${sources[@]}" --config 'profile.dist.trim-paths="all"' "${@:2}")
}

# linked CARGO'S_OUTPUT: every file and library not our own that went into a program. What is on no list here needs a notice first.
linked() {
  local name crates files
  crates=$(sed -n '/^{/p' "$1" | jq -r 'select(.reason == "compiler-artifact") | .package_id | select(startswith("path+file://") | not)' | sed -E 's/.*[#/]([^#/@]+)@.*/\1/' | sort -u)
  for name in $crates; do
    case $name in
      libc) echo "crate $name" ;;
      *) die "the crate $name is linked into a program, and THIRD-PARTY.txt has no notice of it" ;;
    esac
  done
  # rustc says how it calls the linker. Its own temporary files have the objects of our code and a list of symbols.
  files=$(grep -v '^{' "$1" | grep -oE '"[^"]+\.(o|a|rlib|so)"|"-l[^"]+"' | tr -d '"' | sort -u) || die "rustc didn't say what it linked"
  while read -r name; do
    case $name in
      "$scratch"/target/* | */rustc??????/*.o) ;;
      */self-contained/*crt1.o | */self-contained/crt[in].o | */self-contained/libc.a | -lc) echo "musl" ;;
      */self-contained/crtbegin*.o | */self-contained/crtend*.o | */self-contained/libunwind.a | -lunwind) echo "llvm" ;;
      */lib/rustlib/*/lib/lib*.rlib) echo "rust" ;;
      *) die "$name is linked into a program, and THIRD-PARTY.txt has no notice of it" ;;
    esac
  done <<<"$files"
}

# third_party DIR LINKED: THIRD-PARTY.txt and the longer texts beside it.
third_party() {
  local rust crate
  rust=$(cd "$root" && rustc --print sysroot)/share/doc/rust
  mkdir "$1/third-party"
  {
    echo "What is linked into the programs of this archive and isn't Rootstock's own. All of it may be passed on in this form, with these notices."
    echo
    echo "Arm's machine-readable architecture (BSD-3-Clause)"
    echo "  Tables made from it are compiled into every program. Notice: spec/LICENSE-ARM"
    echo "Rust's standard library and compiler-builtins, with the crates they use (MIT or Apache-2.0, and others)"
    echo "  $(cd "$root" && rustc --version). Notices: third-party/rust-library.html. Source: https://github.com/rust-lang/rust"
    /bin/cp "$rust/COPYRIGHT-library.html" "$1/third-party/rust-library.html"
    /bin/cp "$rust/licenses/Apache-2.0.txt" "$rust/licenses/MIT.txt" "$1/third-party/"
    if grep -qx llvm "$2"; then
      echo "LLVM's libunwind and the start and end of a program from its compiler-rt (Apache-2.0 WITH LLVM-exception)"
      echo "  In bin/. Licence: third-party/Apache-2.0.txt with third-party/LLVM-exception.txt. Source: https://github.com/rust-lang/llvm-project"
      /bin/cp "$rust/licenses/LLVM-exception.txt" "$1/third-party/"
    fi
    if grep -qx musl "$2"; then
      echo "musl, the C library (MIT)"
      echo "  In bin/. Notice: third-party/musl.txt. Source: https://musl.libc.org"
      /bin/cp "$root/.github/notices/musl.txt" "$1/third-party/"
    fi
    if grep -qx 'crate libc' "$2"; then
      crate=$(in_tree metadata --format-version 1 2>/dev/null | jq -r '.packages[] | select(.name == "libc") | "\(.version) \(.manifest_path)"')
      echo "The crate libc ${crate%% *} (MIT or Apache-2.0)"
      echo "  In bin/. Notice: third-party/libc-crate.txt. Source: vendor/ in Rootstock's source file"
      /bin/cp "$(dirname "${crate#* }")/LICENSE-MIT" "$1/third-party/libc-crate.txt"
    fi
  } >"$1/THIRD-PARTY.txt"
}

readme() { # x86_64|arm64
  cat <<EOF
Rootstock $(known version) for Linux on $([[ $1 == arm64 ]] && echo "plain arm64: arm64e software" || echo "x86-64: arm64 and arm64e software")

Rootstock is in beta. https://github.com/steelbrain/rootstock says what it can run, on which CPUs, and what its limits are.

bin/run-user PROGRAM [ARGS...]
  Runs a static arm64 Linux program as a command. It needs nothing else, and no special rights.

EOF
  if [[ $1 == x86_64 ]]; then
    cat <<EOF
bin/linux KERNEL [INITRAMFS] [--cpus N] [--memory MIB] [--append WORDS] [--store FILE]
  Starts an arm64 Linux in a virtual machine, with its console on your terminal. Ctrl-] ends it at once. You need the right to use /dev/kvm. Kernels
  with 47 bits of address or fewer run faster than those with 48: https://github.com/steelbrain/rootstock/tree/master/crates/run-vm#linux-from-a-distribution
  says which do, and where to get one.

monitor/monitor.bin
  Runs a whole arm64 system in a KVM virtual machine. It is the file that a virtual machine monitor loads, by the rules in
  include/monitor_abi.h. $loaded_by
monitor/monitor.elf
  The same with its symbols. The monitor's log has addresses such as +0x1234 when something is wrong:
  llvm-symbolizer -i -C -f -e monitor/monitor.elf 0x1234
EOF
  else
    cat <<EOF
monitor/monitor-arm64.bin
  Runs a whole arm64e Linux in a KVM virtual machine. QEMU starts it on its machine "virt" with a GICv2, in place of a kernel:
  crates/monitor-arm64 in the source says how the memory has to look.
monitor/monitor-arm64.elf
  The same with its symbols.
EOF
  fi
  cat <<EOF

Rootstock's licence is GPL-2.0-or-later OR LGPL-3.0-or-later, at your choice: LICENSE and LICENSES/. What else is in the programs is in
THIRD-PARTY.txt. The complete source is rootstock-$(known version)-source.tar.gz in the same release. VERSION names the commit and the compiler.
EOF
}

# same_bytes ELF FLAT: whether the file that was linked flat is what the ELF file has in memory.
same_bytes() {
  local offset address size first='' end=0
  while read -r offset address size; do
    first=${first:-$address}
    cmp -n "$((size))" -i "$((offset)):$((address - first))" "$1" "$2" || return 1
    end=$((address - first + size))
  done < <(readelf -lW "$1" | awk '$1 == "LOAD" && $5 != "0x000000" { print $2, $3, $5 }')
  [[ $end != 0 && $(stat -c %s "$2") == "$end" ]]
}

programs() { # OUT
  local out version arch file package kind name target dir made
  mkdir -p "$1" && out=$(cd "$1" && pwd) && version=$(known version)
  vendored
  (cd "$root" && rustup target add x86_64-unknown-linux-musl) # The others are in rust-toolchain.toml.
  # The script of monitor-arm64 has the linker write a flat file. The same call once more writes the ELF file.
  cat >"$scratch/link-twice" <<EOF
#!/bin/sh
rust-lld "\$@" && exec rust-lld "\$@" --oformat=elf -o "$scratch/twin.elf"
EOF
  chmod +x "$scratch/link-twice"
  while read -r arch file package kind name target; do
    [[ -n $arch ]] || continue
    dir=$scratch/rootstock-$version-$arch
    mkdir -p "$(dirname "$dir/$file")"
    in_tree rustc -p "$package" "$kind" "$name" --profile dist --target "$target" --message-format=json-render-diagnostics -- --print link-args >"$scratch/said"
    linked "$scratch/said" >"$scratch/linked"
    cat "$scratch/linked" >>"$scratch/linked-$arch"
    made=$(sed -n '/^{/p' "$scratch/said" | jq -r 'select(.reason == "compiler-artifact") | .executable // empty')
    case $target in
      x86_64-unknown-none)
        /bin/cp "$made" "$dir/$file.elf"
        in_tree run -q -p run-vm --example flat -- "$dir/$file.elf" "$dir/$file.bin"
        ;;
      aarch64-unknown-none-softfloat)
        /bin/cp "$made" "$dir/$file.bin"
        /bin/cp "$scratch/twin.elf" "$dir/$file.elf"
        same_bytes "$dir/$file.elf" "$dir/$file.bin" || die "$file.elf isn't $file.bin with symbols"
        ;;
      *) /bin/cp "$made" "$dir/$file" ;;
    esac
  done <<<"$programs"
  mkdir "$scratch/rootstock-$version-x86_64/include"
  /bin/cp "$root/crates/abi/include/monitor_abi.h" "$scratch/rootstock-$version-x86_64/include/"
  for arch in x86_64 arm64; do
    dir=$scratch/rootstock-$version-$arch
    /bin/cp -R "$root/LICENSE" "$root/LICENSES" "$dir/"
    mkdir "$dir/spec"
    /bin/cp "$root/spec/LICENSE-ARM" "$dir/spec/"
    readme "$arch" >"$dir/README.txt"
    version_file >"$dir/VERSION"
    third_party "$dir" "$scratch/linked-$arch"
    pack "$dir" "$out/rootstock-$version-$arch.tar.gz"
  done
}

source_file() { # OUT
  local out dir
  mkdir -p "$1" && out=$(cd "$1" && pwd)
  dir=$scratch/source/rootstock-$(known version)
  mkdir -p "$dir"
  git -C "$root" archive HEAD | tar -x -C "$dir"
  (cd "$dir" && cargo vendor -q --locked --versioned-dirs vendor >/dev/null)
  {
    version_file
    echo
    echo "This is the complete source of the programs in this release, with their dependencies in vendor/. On x86-64 Linux with a C compiler,"
    echo "rustup, jq and binutils, this builds them, without the network once rustup has the compiler:"
    echo
    echo "  .github/release.sh programs OUT"
  } >"$dir/VERSION"
  pack "$dir" "$out/$(basename "$dir")-source.tar.gz"
}

# --- Checking ---

try() { # ARCHIVE HELLO
  local dir said
  dir=$(mktemp -d "$scratch/try.XXXXXX")
  tar -xzf "$1" -C "$dir" --strip-components=1
  said=$("$dir/bin/run-user" "$2")
  [[ $said == 'hello from aarch64' ]] || die "$1: run-user ran $2, which said \"$said\""
  echo "$(basename "$1"): $said"
}

check() { # OUT
  local out version arch dir name words found again
  out=$(cd "$1" && pwd) version=$(known version)
  mkdir "$scratch/unpacked" "$scratch/again"
  for arch in x86_64 arm64 source; do
    tar -xzf "$out/rootstock-$version-$arch.tar.gz" -C "$scratch/unpacked"
  done
  words=("$HOME/" "$root/" "$(dirname "$scratch")/tmp." "${CARGO_HOME:-$HOME/.cargo}/" "${RUSTUP_HOME:-$HOME/.rustup}/" "$(uname -n)" /home/)
  for arch in x86_64 arm64; do
    dir=$scratch/unpacked/rootstock-$version-$arch
    for name in LICENSE LICENSES/GPL-2.0-or-later.txt LICENSES/LGPL-3.0-or-later.txt spec/LICENSE-ARM THIRD-PARTY.txt third-party/rust-library.html \
      third-party/musl.txt third-party/libc-crate.txt third-party/LLVM-exception.txt VERSION README.txt; do
      [[ -s $dir/$name ]] || die "the archive for $arch has no $name"
    done
    found=$(grep -raoF "${words[@]/#/-e}" "$dir/bin" "$dir/monitor" | sort | uniq -c | head -20) || true
    [[ -z $found ]] || die "the programs for $arch name the machine that built them: $found"
    [[ $arch != x86_64 ]] || grep -qaF "$version" "$dir/monitor/monitor.bin" || die "the monitor doesn't know its version"
    while read -r name; do
      ! readelf -lW "$name" | grep -q INTERP || die "$name isn't static"
    done < <(find "$dir/bin" -type f)
  done
  # In a directory of another name, with nothing that cargo has kept here.
  again=$scratch/unpacked/rootstock-$version
  CARGO_HOME="$scratch/cargo" "$again/.github/release.sh" programs "$scratch/again"
  mkdir "$scratch/second"
  for arch in x86_64 arm64; do
    tar -xzf "$scratch/again/rootstock-$version-$arch.tar.gz" -C "$scratch/second"
    dir=rootstock-$version-$arch
    # The source is complete, as this was built from it. That the bytes are the same is more than a release has to have.
    found=$(diff -rq "$scratch/unpacked/$dir" "$scratch/second/$dir" | sed "s|$scratch/||g") || true
    if [[ -z $found ]]; then echo "$dir: the same, byte for byte, when it is built from the source file"; else
      while read -r name; do echo "::warning::the second build: $name"; done <<<"$found"
    fi
  done
  # The README's first program.
  echo 'fn main() { println!("hello from {}", std::env::consts::ARCH) }' >"$scratch/hello.rs"
  (cd "$root" && rustc --target aarch64-unknown-linux-musl -C linker=rust-lld -o "$out/hello" "$scratch/hello.rs")
  try "$out/rootstock-$version-x86_64.tar.gz" "$out/hello"
  (cd "$out" && sha256sum rootstock-*.tar.gz >SHA256SUMS && cat SHA256SUMS)
}

# --- When, and what goes ---

# due NOW VERSION: a nightly if this commit has none, and a weekly on Mondays (UTC) or when the newest is over 7 days old or there is none.
due() {
  jq -r --argjson now "$1" --arg version "$2" --arg re "^$version_re\$" '
    map(select(.isDraft | not)) as $out
    | ($out | map(select(.tagName | test($re)))) as $weeklies
    | ($weeklies | map(.publishedAt | fromdateiso8601) | max) as $last
    | "nightly=\($out | any(.tagName == "nightly-" + $version) | not)",
      "weekly=\(($weeklies | any(.tagName == $version) | not)
        and (($now | gmtime | .[6]) == 1 or $last == null or $last < $now - 7 * 86400))"'
}

# old NOW KEPT: the nightlies that go. KEPT has the tag of one that stays in each line, and comments.
old() {
  jq -r --argjson now "$1" --rawfile kept "$2" --arg re "^nightly-$version_re\$" '
    ($kept | split("\n")) as $kept
    | map(select(.isPrerelease and (.isDraft | not) and (.tagName | test($re))))
    | sort_by(.publishedAt) | .[:-1][]
    | select(.tagName | IN($kept[]) | not)
    | select((.publishedAt | fromdateiso8601) < $now - 14 * 86400) | .tagName'
}

last_weekly() {
  jq -r --arg re "^$version_re\$" '
    map(select((.isDraft | not) and (.tagName | test($re)))) | sort_by(.publishedAt) | last | .tagName // empty'
}

selftest() {
  local all idle at version of want got
  release() { jq -nc --arg tag "$1" --argjson pre "$2" --argjson draft "$3" --arg at "$4" '{tagName: $tag, isPrerelease: $pre, isDraft: $draft, publishedAt: (if $at == "" then null else $at end)}'; }
  same() { [[ $2 == "$3" ]] || die "selftest: $1: \"$2\" and not \"$3\""; }
  printf '# Kept.\nnightly-2026-12-01.aaaaaaa\n' >"$scratch/kept"
  # The newest weekly came out on Tuesday 2026-12-01. Nothing below it is a weekly or a nightly, whatever it is called.
  all=$({
    release 2026-11-24.1111111 true false 2026-11-24T08:10:00Z
    release 2026-12-01.2222222 true false 2026-12-01T08:10:00Z
    release nightly-2026-12-01.aaaaaaa true false 2026-12-01T08:10:00Z
    release nightly-2026-12-02.bbbbbbb true false 2026-12-02T08:10:00Z
    release nightly-2026-12-08.ccccccc true false 2026-12-08T08:30:00Z
    release nightly-2026-12-14.ddddddd true false 2026-12-14T08:10:00Z
    release 2026-12-12.4444444 false true ''
    release nightly-2026-11-02.eeeeeee true true ''
    release nightly-2026-11-03.fffffff false false 2026-11-03T08:10:00Z
    release nightly-by-hand true false 2026-11-01T08:10:00Z
    release rehearsal-2026-11-01.5555555 true false 2026-11-01T08:10:00Z
    release first-try false false 2026-12-14T08:10:00Z
    release v0.1.0-beta.1 true false 2026-11-01T08:10:00Z
    release v0.1.0 false false 2026-12-14T08:10:00Z
  } | jq -s .)
  idle=$(jq '[.[] | select(.tagName | endswith("aaaaaaa") or endswith("bbbbbbb"))]' <<<"$all")
  # 1797321600 is Tuesday 2026-12-15, 08:00 UTC.
  same "what goes" "$(old 1797926400 /dev/null <<<"$all" | xargs)" 'nightly-2026-12-01.aaaaaaa nightly-2026-12-02.bbbbbbb'
  same "what goes with one kept" "$(old 1797926400 "$scratch/kept" <<<"$all")" nightly-2026-12-02.bbbbbbb
  same "what goes a week before" "$(old 1797321600 /dev/null <<<"$all")" ''
  same "what goes after an idle month" "$(old 1799321600 /dev/null <<<"$idle")" nightly-2026-12-01.aaaaaaa
  same "what goes of none" "$(old 1797321600 /dev/null <<<'[]')" ''
  same "the last weekly" "$(last_weekly <<<"$all")" 2026-12-01.2222222
  same "the last weekly of none" "$(last_weekly <<<'[]')" ''
  while read -r at version of want; do
    case $of in all) got=$all ;; idle) got=$idle ;; none) got='[]' ;; esac
    same "due at $(date -u -d "@$at" '+%a %F %R') for $version of $of" "$(due "$at" "$version" <<<"$got" | sed 's/.*=//' | xargs | tr ' ' ,)" "$want"
  done <<'EOF'
1796198400 2026-12-02.9999999 all true,false
1796630400 2026-12-06.9999999 all true,true
1796630400 2026-12-01.2222222 all true,false
1796717100 2026-12-08.9999999 all true,false
1796717700 2026-12-08.9999999 all true,true
1797321600 2026-12-14.ddddddd all false,true
1797321600 2026-12-02.bbbbbbb idle false,true
1797321600 2026-12-15.9999999 none true,true
EOF
  while read -r at version of want; do
    got=no
    ! GITHUB_EVENT_NAME=$at GITHUB_REF=refs/heads/$version ours "$of" || got=yes
    same "whether a run by $at on $version publishes a $of release" "$got" "$want"
  done <<'EOF'
workflow_dispatch master versioned yes
workflow_dispatch public/beta4 versioned no
workflow_dispatch public/release-0.1.0-beta.5.1 versioned yes
push public/release-0.1.0-beta.5.1 versioned no
workflow_dispatch public/release-rehearsal versioned no
workflow_dispatch public/release-0.1.0-beta.5.1 nightly no
workflow_dispatch public/release-0.1.0-beta.5.1 page no
workflow_dispatch master page yes
schedule master versioned no
schedule master nightly yes
schedule master weekly yes
workflow_dispatch master weekly no
workflow_dispatch public/beta4 nightly no
push public/release-rehearsal rehearsal yes
push master rehearsal no
EOF
  while read -r version want; do
    got=no
    ! is_version "$version" || got=yes
    same "whether $version is a version" "$got" "$want"
  done <<'EOF'
0.1.0 yes
0.1.0-beta.5 yes
0.1.0-beta.5.1 yes
0.1.0-beta.5.0 no
0.1.0-beta.5.1.1 no
0.1.0.1 no
2026-12-29.1234567 no
EOF
  while read -r at version of; do
    same "what $version mends on $at" "$(GITHUB_REF=refs/heads/$at mended "$version")" "${of:-}"
  done <<'EOF'
public/release-0.1.0-beta.5.1 0.1.0-beta.5.1 0.1.0-beta.5
public/release-0.1.0-beta.5.12 0.1.0-beta.5.12 0.1.0-beta.5
public/release-0.1.0-beta.5.1 0.1.0-beta.5.2
public/release-0.1.0-beta.6 0.1.0-beta.6
public/release-0.1.0-beta.5.0 0.1.0-beta.5.0
master 0.1.0-beta.5.1
EOF
  printf '# Why.\n2026-12-01.2222222 Use another.\n' >"$scratch/warned"
  same "the warning on a build" "$(warning 2026-12-01.2222222 "$scratch/warned")" 'Use another.'
  ! (warning nightly-2026-12-01.2222222 "$scratch/warned") 2>/dev/null || die "selftest: a build has the warning of another"
  got=$(printf 'A page.\n\n> A quote.\n' | warned 'Old.' | warned 'Use another.')
  same "a page that is warned of twice" "$got" $'> **Warning:** Use another.\n\nA page.\n\n> A quote.'
  ! (GITHUB_ACTIONS=true GITHUB_EVENT_NAME=workflow_dispatch GITHUB_REF=refs/heads/public/beta4 does versioned true) 2>/dev/null ||
    die "selftest: a run on GitHub that may not publish ends as if it had"
  echo "selftest: passed"
}

# --- GitHub ---

# ours WHAT: whether this run of the workflow may do that. Else it is only said.
ours() {
  case $1 in
    rehearsal) [[ ${GITHUB_EVENT_NAME:-} == push && ${GITHUB_REF:-} == refs/heads/public/release-rehearsal ]] ;;
    versioned) [[ ${GITHUB_EVENT_NAME:-} == workflow_dispatch && ${GITHUB_REF:-} =~ ^refs/heads/(master|public/release-[0-9].*)$ ]] ;;
    page) [[ ${GITHUB_EVENT_NAME:-} == workflow_dispatch && ${GITHUB_REF:-} == refs/heads/master ]] ;;
    nightly) [[ ${GITHUB_EVENT_NAME:-} =~ ^(schedule|workflow_dispatch)$ && ${GITHUB_REF:-} =~ ^refs/heads/(master|development)$ ]] ;;
    *) [[ ${GITHUB_EVENT_NAME:-} == schedule && ${GITHUB_REF:-} =~ ^refs/heads/(master|development)$ ]] ;;
  esac
}

# does WHAT COMMAND...: the command, or how it reads.
does() {
  if ours "$1"; then "${@:2}"; else
    # A run that does nothing must not end as if it had.
    [[ -z ${GITHUB_ACTIONS:-} ]] || refused "$1"
    printf 'would run:'
    printf ' %q' "${@:2}"
    echo
  fi
}

refused() {
  die "no $1 release comes of a run by ${GITHUB_EVENT_NAME:-hand} on ${GITHUB_REF:-no branch}: \`ours\` says which do"
}

tag_of() { # nightly|weekly|versioned|rehearsal VERSION
  case $1 in
    nightly | rehearsal) echo "$1-$2" ;;
    weekly) echo "$2" ;;
    versioned) echo "v$2" ;;
    *) die "$1 is no kind of release" ;;
  esac
}

# mended VERSION: the released version that VERSION mends, 0.1.0-beta.5 for 0.1.0-beta.5.1, if this run is on its own branch, public/release-VERSION. Else nothing.
mended() {
  [[ ${GITHUB_REF:-} == "refs/heads/public/release-$1" && $1 =~ ^([0-9]+\.[0-9]+\.[0-9]+-[a-z]+\.[0-9]+)\.[1-9][0-9]*$ ]] || return 0
  echo "${BASH_REMATCH[1]}"
}

may() { # nightly|weekly|versioned|rehearsal VERSION COMMIT
  local tag of=''
  tag=$(tag_of "$1" "$2")
  ours "$1" || refused "$1"
  if [[ $1 == versioned ]]; then
    of=$(mended "$2")
    [[ -n $of || $GITHUB_REF == refs/heads/master ]] || die "$GITHUB_REF isn't the branch of a mend that is called $2"
  fi
  # What is released is on master, but for a mend of a released version, which has that one below it and none of what master got since.
  if [[ -n $of ]]; then
    [[ $(gh api "repos/$GH_REPO/compare/v$of...$3" --jq .status) == ahead ]] || die "$3 doesn't begin at the released v$of"
  else
    [[ $1 == rehearsal || $(gh api "repos/$GH_REPO/compare/$3...master" --jq .status) =~ ^(identical|ahead)$ ]] || die "$3 isn't on master"
  fi
  [[ -z $(git -C "$root" ls-remote --tags "https://github.com/$GH_REPO" "refs/tags/$tag") ]] || die "$tag is there already"
}

word() { # COMMIT [asked]
  local now why branch=hold
  [[ ${2:-} != asked ]] || branch=publish
  for _ in $(seq 900); do
    # Without an answer it waits too.
    if now=$(git ls-remote "https://github.com/$GH_REPO" "refs/heads/public/$branch" | cut -f1); then
      case $branch in
        publish) [[ $now != "$1" ]] || { echo "public/publish is at $1"; return; } ;;
        hold) [[ -n $now ]] || { echo "nothing holds $1 back"; return; } ;;
      esac
      why="public/$branch is at ${now:-nothing}"
    else why="GitHub doesn't say whether it may"; fi
    sleep 20
  done
  die "$1 is not published: $why"
}

listing() {
  gh release list --limit 1000 --json tagName,isPrerelease,isDraft,publishedAt
}

notes() { # nightly|weekly|versioned|rehearsal VERSION COMMIT
  local linux=''
  # The script of that commit says what is in its archives.
  ! grep -q '^x86_64 bin/linux ' "${script:-$0}" || linux=" \`linux\`, which starts an arm64 Linux in a virtual machine,"
  echo "Rootstock runs arm64 and arm64e software, unmodified, on CPUs that can't run it by themselves. **It is in beta.**"
  echo "[The README](https://github.com/steelbrain/rootstock#readme) says what it can run, which CPUs it was tested on, and its limits."
  echo
  case $1 in
    nightly) echo "This is a nightly build of commit $3. It goes away after two weeks." && echo &&
      echo "Most nightlies translate otherwise than the version before, and then don't use its translation file: the first start after a change is as slow as a very first one." ;;
    weekly) echo "This is the weekly build, of commit $3. Weekly builds stay." ;;
    versioned) changes "$2" && echo && echo "Built from commit $3." ;;
    rehearsal) echo "This is a test of how releases are made. It goes away at once." ;;
  esac
  cat <<EOF

| File | What it is | What it needs |
|---|---|---|
| \`rootstock-$2-x86_64.tar.gz\` | \`run-user\`, which runs static arm64 Linux programs as commands,$linux and the monitor for whole systems, macOS among them | Linux on x86-64. Virtual machines need KVM |
| \`rootstock-$2-arm64.tar.gz\` | \`run-user\` and the monitor for plain arm64, which run arm64e software there | Linux on arm64. The monitor needs KVM and QEMU |
| \`rootstock-$2-source.tar.gz\` | The complete source of both, dependencies included, and how to build them | |
| \`SHA256SUMS\` | The sums of these | |

To try it on an x86-64 PC, unpack the first and give it any static arm64 Linux program:

\`\`\`sh
tar xzf rootstock-$2-x86_64.tar.gz
./rootstock-$2-x86_64/bin/run-user PROGRAM [ARGS...]
\`\`\`

**macOS doesn't run with these files alone.** $loaded_by

These files are built on GitHub's machines from the commit above, after \`cargo xtask check\` has passed on it. The virtual
machine tests aren't part of that: they run on machines of our own.

License: GPL-2.0-or-later OR LGPL-3.0-or-later. \`THIRD-PARTY.txt\` in each archive names what else is in the programs.
EOF
}

# Text as a release's page has to have it. There a line's end is a line's end, and a link has no place to begin from. It leads to the text as it
# is now: what a guide said on the day of the release may have been wrong, or have changed since.
page() {
  sed -E 's#\]\(([^):]+)\)#](https://github.com/steelbrain/rootstock/blob/master/\1)#g' | awk '
    /^```/ { code = !code }
    code || /^```/ || /^ *$/ || /^[-#|]/ { if (NR > 1) print ""; printf "%s", $0; whole = code || /^```/ || /^ *$/ || /^[#|]/; next }
    whole { print ""; printf "%s", $0; whole = 0; next }
    { sub(/^ */, ""); printf "%s%s", (NR > 1) ? " " : "", $0 }
    END { print "" }'
}

publish() { # nightly|weekly|versioned|rehearsal VERSION COMMIT DIR
  local kind=$1 version=$2 commit=$3 tag title args last want got
  local files=("$4"/rootstock-*.tar.gz "$4/SHA256SUMS")
  tag=$(tag_of "$kind" "$version")
  [[ -z ${GITHUB_ACTIONS:-} ]] || may "$kind" "$version" "$commit"
  (cd "$4" && sha256sum --quiet -c SHA256SUMS) && [[ ${#files[@]} == 4 ]] || die "$4 doesn't have the three archives and their sums"
  notes "$kind" "$version" "$commit" >"$scratch/words"
  page <"$scratch/words" >"$scratch/notes"
  # While Rootstock is in beta GitHub is to call none of them the latest.
  args=(--target "$commit" --notes-file "$scratch/notes" --prerelease --latest=false)
  case $kind in
    versioned) title="Rootstock $version" ;;
    weekly)
      # GitHub adds what has changed since. The first one would list all of history.
      last=$(listing | last_weekly)
      [[ -z $last ]] || args+=(--generate-notes --notes-start-tag "$last")
      ;;
  esac
  does "$kind" gh release create "$tag" "${files[@]}" --title "${title:-$tag}" "${args[@]}"
  if ! ours "$kind"; then
    cat "$scratch/notes"
    return
  fi
  want=$({ echo true; stat -c '%n %s' "${files[@]}" | sed 's|.*/||' | sort; })
  got=$(gh release view "$tag" --json isPrerelease,assets --jq '.isPrerelease, (.assets | sort_by(.name)[] | "\(.name) \(.size)")')
  [[ $(sort <<<"$got") == "$(sort <<<"$want")" ]] || die "$tag is out, but GitHub has of it: $got"
  gh release download "$tag" --dir "$scratch/back"
  (cd "$scratch/back" && sha256sum --quiet -c SHA256SUMS) || die "$tag is out, but its files come back otherwise"
  echo "$tag is out, and its files come back as they were"
}

prune() {
  local tag
  for tag in $(listing | old "$(date -u +%s)" "$root/.github/kept-nightlies"); do
    does nightly gh release delete "$tag" --yes --cleanup-tag
  done
}

# warning TAG FILE: what FILE has for it.
warning() {
  awk -v tag="$1" '$1 == tag { sub(/^[^ ]+ +/, ""); print; some = 1 } END { exit !some }' "$2" || die "$2 has nothing on $1"
}

# warned WARNING: the page on stdin with that alone above it, whatever warning was there.
warned() {
  printf '> **Warning:** %s\n\n' "$1"
  awk '!begun && (/^> \*\*Warning:\*\* / || /^ *$/) { next } { begun = 1; print }'
}

text() { # VERSION or TAG
  local commit words script=$scratch/then
  if [[ $1 =~ ^(nightly-)?$version_re$ ]]; then
    words=$(warning "$1" "$root/.github/warned-builds")
    gh release view "$1" --json body --jq .body | tr -d '\r' >"$scratch/page"
    warned "$words" <"$scratch/page" >"$scratch/new"
    diff "$scratch/page" "$scratch/new" || true
    does page gh release edit "$1" --notes-file "$scratch/new"
    return
  fi
  gh release view "v$1" --json body --jq .body | tr -d '\r' >"$scratch/page"
  commit=$(gh release view "v$1" --json targetCommitish --jq .targetCommitish)
  gh api "repos/$GH_REPO/contents/.github/release.sh?ref=$commit" -H 'Accept: application/vnd.github.raw' >"$script"
  notes versioned "$1" "$commit" >"$scratch/words"
  page <"$scratch/words" >"$scratch/new"
  diff "$scratch/page" "$scratch/new" || true
  does page gh release edit "v$1" --notes-file "$scratch/new"
}

unrehearse() { # VERSION
  local tag=rehearsal-$1
  does rehearsal gh release delete "$tag" --yes --cleanup-tag
  ! ours rehearsal || [[ -z $(git -C "$root" ls-remote --tags origin "refs/tags/$tag") ]] || die "the tag $tag is still there"
}

usage() {
  sed -n '2,/^set -/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//' >&2
  exit 2
}

case "${1:-} $#" in
  'version 1') known version ;;
  'programs 2') programs "$2" ;;
  'source 2') source_file "$2" ;;
  'check 2') check "$2" ;;
  'try 3') try "$2" "$3" ;;
  'due 3') due "$2" "$3" ;;
  'selftest 1') selftest ;;
  'may 4') may "$2" "$3" "$4" ;;
  'word 2' | 'word 3') word "$2" "${3:-}" ;;
  'publish 5') publish "$2" "$3" "$4" "$5" ;;
  'prune 1') prune ;;
  'text 2') text "$2" ;;
  'unrehearse 2') unrehearse "$2" ;;
  *) usage ;;
esac
