#!/usr/bin/env bash
# Version and release helper shared by borer-core, borer-cli and shuttle.
# Keep the three copies identical.
#
#   ./release.sh dev [patch|minor|major]  start a version: bump it, depend on sibling checkouts
#   ./release.sh patch                     depend on sibling checkouts (no version change)
#   ./release.sh unpatch                   depend on published versions (no commit)
#   ./release.sh publish                   crates.io crates: release commit + tag, cargo publish
#   ./release.sh push                      depend on published versions, commit, git push
#   ./release.sh release                   binaries (publish = false): release commit + tag, git push
#   ./release.sh status                    show the version and where dependencies come from
#
# Sibling checkouts are looked up in $LOCAL_ROOT (default ..).
# YES=1 skips the confirmation; DRY_RUN=1 runs cargo publish / git push with
# --dry-run (local commits stay, the release tag is removed again).
set -euo pipefail

cd "$(dirname "$0")"

FAMILY="borer-core borer-cli"
LOCAL_ROOT="${LOCAL_ROOT:-..}"
MANIFEST=Cargo.toml
# How long to wait for a just-published crate to show up in the index / mirror.
MIRROR_WAIT="${MIRROR_WAIT:-600}"

die() { printf 'error: %s\n' "$*" >&2; exit 1; }
info() { printf '==> %s\n' "$*"; }

# --- Cargo.toml --------------------------------------------------------------

# pkg_field <manifest> <key>: a string field of [package].
pkg_field() {
    K="$2" perl -ne '
        if (/^\[(.+)\]\s*$/) { $s = $1 }
        elsif ($s eq "package" && /^\s*\Q$ENV{K}\E\s*=\s*"([^"]*)"/) { print $1; exit }
    ' "$1"
}

publishable() {
    ! perl -ne '
        if (/^\[(.+)\]\s*$/) { $s = $1 }
        elsif ($s eq "package" && /^\s*publish\s*=\s*false/) { $f = 1 }
        END { exit !$f }
    ' "$MANIFEST"
}

set_package_version() {
    V="$1" perl -i -pe '
        if (/^\[(.+)\]\s*$/) { $s = $1 }
        elsif ($s eq "package" && !$done && s/^(\s*version\s*=\s*)"[^"]*"/$1"$ENV{V}"/) { $done = 1 }
    ' "$MANIFEST"
}

# Members of $FAMILY this crate depends on.
local_deps() {
    local d
    for d in $FAMILY; do
        if [ "$d" != "$NAME" ] && D="$d" perl -ne '
            if (/^\[(.+)\]\s*$/) { $s = $1 }
            elsif ($s =~ /^(dev-|build-)?dependencies$/ && /^\s*\Q$ENV{D}\E\s*=/) { $f = 1 }
            END { exit !$f }
        ' "$MANIFEST"; then
            echo "$d"
        fi
    done
    return 0
}

# dep_req <dep>: the version requirement in [dependencies].
dep_req() {
    D="$1" perl -ne '
        if (/^\[(.+)\]\s*$/) { $s = $1 }
        elsif ($s =~ /^(dev-|build-)?dependencies$/ && /^\s*\Q$ENV{D}\E\s*=\s*(.*)$/) {
            my $v = $1;
            print $v =~ /^"([^"]*)"/ ? $1 : $v =~ /version\s*=\s*"([^"]*)"/ ? $1 : "";
            exit;
        }
    ' "$MANIFEST"
}

# set_dep_req <dep> <version>: require exactly this version (and drop any `path`).
set_dep_req() {
    D="$1" V="$2" perl -i -pe '
        if (/^\[(.+)\]\s*$/) { $s = $1 }
        elsif ($s =~ /^(dev-|build-)?dependencies$/ && /^(\s*\Q$ENV{D}\E\s*=\s*)(.*)$/) {
            my ($k, $v) = ($1, $2);
            if ($v =~ /^"/) {
                $v = qq("$ENV{V}");
            } else {
                $v =~ s/\s*path\s*=\s*"[^"]*"\s*,?//;
                $v =~ s/version\s*=\s*"[^"]*"/version = "$ENV{V}"/
                    or $v =~ s/^\{\s*/{ version = "$ENV{V}", /;
                $v =~ s/,\s*\}/ }/;
            }
            $_ = "$k$v\n";
        }
    ' "$MANIFEST"
}

# has_patch <dep>: whether [patch.crates-io] points <dep> somewhere.
has_patch() {
    D="$1" perl -ne '
        if (/^\[(.+)\]\s*$/) { $s = $1 }
        elsif ($s eq "patch.crates-io" && /^\s*\Q$ENV{D}\E\s*=/) { $f = 1 }
        END { exit !$f }
    ' "$MANIFEST"
}

# remove_patches <deps...>: drop our entries; drop the table if nothing else is left.
remove_patches() {
    DEPS="$*" perl -i -0777 -ne '
        my %ours = map { $_ => 1 } split " ", $ENV{DEPS};
        my (@out, @sec);
        my $in = 0;
        my $flush = sub {
            my @keep = grep { !(/^\s*([\w-]+)\s*=/ && $ours{$1}) } @sec;
            push @out, @keep if grep { /^\s*[^#\s]/ } @keep[1 .. $#keep];
            @sec = ();
            $in = 0;
        };
        for (split /^/) {
            if (/^\[/) {
                $flush->() if $in;
                if (/^\[patch\.crates-io\]\s*$/) { $in = 1; push @sec, $_; next }
            }
            if ($in) { push @sec, $_ } else { push @out, $_ }
        }
        $flush->() if $in;
        my $t = join "", @out;
        $t =~ s/\n{3,}/\n\n/g;
        $t =~ s/\s*\z/\n/;
        print $t;
    ' "$MANIFEST"
}

# add_patches <deps...>: point each dep at $LOCAL_ROOT/<dep>.
add_patches() {
    local lines="" d
    for d in "$@"; do lines="$lines$d = { path = \"$LOCAL_ROOT/$d\" }\n"; done
    remove_patches "$@"
    LINES="$lines" perl -i -0777 -pe '
        my $l = $ENV{LINES};
        $l =~ s/\\n/\n/g;
        s/^(\[patch\.crates-io\][^\n]*\n)/$1$l/m or $_ .= "\n[patch.crates-io]\n$l";
    ' "$MANIFEST"
}

# Re-resolve Cargo.lock, waiting for a mirror that lags behind crates.io.
refresh_lock() {
    local err waited=0
    err=$(mktemp)
    until cargo metadata --format-version 1 >/dev/null 2>"$err"; do
        if ! grep -q "failed to select a version" "$err" || [ "$waited" -ge "$MIRROR_WAIT" ]; then
            cat "$err" >&2
            rm -f "$err"
            die "更新 Cargo.lock 失败"
        fi
        info "依赖还没有同步到 registry 镜像，20 秒后重试"
        sleep 20
        waited=$((waited + 20))
    done
    rm -f "$err"
}

# --- crates.io ---------------------------------------------------------------

index_url() {
    local n
    n=$(printf '%s' "$1" | tr 'A-Z' 'a-z')
    case ${#n} in
        1) echo "https://index.crates.io/1/$n" ;;
        2) echo "https://index.crates.io/2/$n" ;;
        3) echo "https://index.crates.io/3/${n:0:1}/$n" ;;
        *) echo "https://index.crates.io/${n:0:2}/${n:2:2}/$n" ;;
    esac
}

# published <crate> <version>
published() {
    curl -fsS --max-time 15 "$(index_url "$1")" 2>/dev/null | grep -q "\"vers\":\"$2\""
}

wait_published() {
    local waited=0
    until published "$1" "$2"; do
        [ "$waited" -lt "$MIRROR_WAIT" ] || die "等待 $1 $2 出现在 crates.io 索引超时"
        sleep 10
        waited=$((waited + 10))
    done
}

# --- git ---------------------------------------------------------------------

tag_commit() { git rev-parse -q --verify "refs/tags/$1^{commit}" 2>/dev/null || true; }

released() {
    [ -n "$(tag_commit "v$1")" ] && return 0
    publishable && published "$NAME" "$1"
}

require_clean() {
    [ -z "$(git status --porcelain)" ] || die "工作区有未提交的改动，请先提交：
$(git status --short)"
}

BRANCH=""
REMOTE=""
check_branch() {
    local upstream behind
    BRANCH=$(git symbolic-ref --short -q HEAD) || die "当前不在任何分支上"
    upstream=$(git rev-parse --abbrev-ref --symbolic-full-name '@{u}' 2>/dev/null) ||
        die "分支 $BRANCH 没有设置上游分支（git push -u）"
    REMOTE=${upstream%%/*}
    git fetch -q "$REMOTE"
    behind=$(git rev-list --count "HEAD..$upstream")
    [ "$behind" = 0 ] || die "本地落后 $upstream $behind 个提交，请先 git pull --rebase"
}

# The release tag must be free or already on HEAD.
check_tag() {
    local c
    c=$(tag_commit "$TAG")
    [ -z "$c" ] || [ "$c" = "$(git rev-parse HEAD)" ] ||
        die "$TAG 已经存在（${c:0:7}），请先 make dev 升级版本"
}

confirm() {
    local ans=""
    [ "${YES:-}" = 1 ] && return 0
    printf '%s [y/N] ' "$1"
    read -r ans || true
    case "$ans" in y | Y | yes) ;; *) die "已取消" ;; esac
}

# --- steps -------------------------------------------------------------------

# Switch local deps to their published versions (the sibling's current version).
use_published_deps() {
    local deps d v
    deps=$(local_deps)
    [ -n "$deps" ] || return 0
    for d in $deps; do
        if [ -f "$LOCAL_ROOT/$d/Cargo.toml" ]; then
            v=$(pkg_field "$LOCAL_ROOT/$d/Cargo.toml" version)
        else
            v=$(dep_req "$d")
        fi
        published "$d" "$v" ||
            die "$d $v 还没有发布到 crates.io，请先在 $LOCAL_ROOT/$d 执行 make publish"
        set_dep_req "$d" "$v"
        info "$d = ${v}（crates.io）"
    done
    # shellcheck disable=SC2086
    remove_patches $deps
    refresh_lock
}

# Clean tree, published deps, checks, then commit what changed with <message>.
finalize() {
    require_clean
    check_branch
    use_published_deps
    if [ -z "$(git status --porcelain)" ] && [ "$(tag_commit "$TAG")" = "$(git rev-parse HEAD)" ]; then
        info "$TAG 已经检查过，跳过检查"
        return 0
    fi
    info "运行检查和测试"
    make check
    cargo test
    if [ -n "$(git status --porcelain)" ]; then
        git commit -qam "$1"
        info "已提交：$1"
    fi
}

bump() {
    local major minor patch rest
    IFS=. read -r major minor patch rest <<EOF
$1
EOF
    patch=${patch%%[-+]*}
    case "$major.$minor.$patch" in
        *[!0-9.]* | .* | *..* | *.) die "无法解析版本号 $1" ;;
    esac
    case "$2" in
        major) echo "$((major + 1)).0.0" ;;
        minor) echo "$major.$((minor + 1)).0" ;;
        patch) echo "$major.$minor.$((patch + 1))" ;;
    esac
}

# --- commands ----------------------------------------------------------------

dry() { [ "${DRY_RUN:-}" = 1 ]; }

git_push() {
    if dry; then git push --dry-run "$REMOTE" "$@"; else git push "$REMOTE" "$@"; fi
}

# Remove the tag created by this run again after a dry run.
dry_cleanup() {
    if dry && [ "$1" = 1 ]; then
        git tag -d "$TAG" >/dev/null
        info "DRY_RUN：已删除本地 tag $TAG"
    fi
}

new_tag() {
    if [ -z "$(tag_commit "$TAG")" ]; then
        git tag -a "$TAG" -m "release $TAG"
        echo 1
    else
        echo 0
    fi
}

cmd_patch() {
    local deps d v
    deps=$(local_deps)
    if [ -z "$deps" ]; then
        info "$NAME 没有本地依赖"
        refresh_lock
        return 0
    fi
    for d in $deps; do
        [ -f "$LOCAL_ROOT/$d/Cargo.toml" ] ||
            die "找不到 $LOCAL_ROOT/${d}，请把 $d 放在同一目录下，或设置 LOCAL_ROOT"
        v=$(pkg_field "$LOCAL_ROOT/$d/Cargo.toml" version)
        set_dep_req "$d" "$v"
        info "$d = $v -> $LOCAL_ROOT/$d"
    done
    # shellcheck disable=SC2086
    add_patches $deps
    refresh_lock
}

cmd_dev() {
    local level="${1:-}" next
    case "$level" in "" | patch | minor | major) ;; *) die "用法：./release.sh dev [patch|minor|major]" ;; esac
    if [ -z "$level" ] && ! released "$VERSION"; then
        info "$NAME $VERSION 还没有发布，继续使用这个版本"
    else
        next=$(bump "$VERSION" "${level:-patch}")
        set_package_version "$next"
        info "$NAME $VERSION -> $next"
        VERSION=$next
    fi
    cmd_patch
}

cmd_unpatch() {
    use_published_deps
    info "已切换到 crates.io 上的版本（未提交）"
}

cmd_publish() {
    local created
    publishable || die "$NAME 不发布到 crates.io（publish = false），请用 make release"
    ! published "$NAME" "$VERSION" || die "$NAME $VERSION 已经在 crates.io 上，请先 make dev 升级版本"
    check_tag
    finalize "release $TAG"
    confirm "发布 $NAME $VERSION 到 crates.io？"
    created=$(new_tag)
    if dry; then
        cargo publish --registry crates-io --dry-run
        dry_cleanup "$created"
        return 0
    fi
    if ! cargo publish --registry crates-io; then
        [ "$created" = 0 ] || git tag -d "$TAG" >/dev/null
        die "cargo publish 失败"
    fi
    info "等待 crates.io 索引更新"
    wait_published "$NAME" "$VERSION"
    info "已发布 $NAME ${VERSION}。下一步：make push 推送代码和 $TAG"
}

cmd_push() {
    local push_tag=""
    finalize "chore: 依赖改为已发布版本"
    # The tag of a published version goes along if the remote does not have it yet.
    if [ -n "$(tag_commit "$TAG")" ] &&
        ! git ls-remote --exit-code --tags "$REMOTE" "refs/tags/$TAG" >/dev/null 2>&1; then
        push_tag=$TAG
    fi
    confirm "推送 $BRANCH${push_tag:+ 和 $push_tag} 到 ${REMOTE}？"
    git_push "$BRANCH"
    [ -z "$push_tag" ] || git_push "refs/tags/$push_tag"
    info "已推送 $BRANCH${push_tag:+ 和 $push_tag}"
}

cmd_release() {
    local created
    ! publishable || die "$NAME 发布到 crates.io：请用 make publish，然后 make push"
    check_tag
    finalize "release $TAG"
    confirm "打 tag $TAG 并推送 $BRANCH 和 $TAG 到 ${REMOTE}（会触发 release 构建）？"
    created=$(new_tag)
    git_push "$BRANCH"
    git_push "refs/tags/$TAG"
    dry_cleanup "$created"
    info "已推送 $BRANCH 和 $TAG"
}

cmd_status() {
    local d state
    if released "$VERSION"; then state="已发布"; else state="开发中"; fi
    echo "$NAME ${VERSION}（${state}）"
    for d in $(local_deps); do
        if has_patch "$d"; then
            echo "  $d = $(dep_req "$d") -> 本地 $LOCAL_ROOT/$d"
        else
            echo "  $d = $(dep_req "$d") -> crates.io"
        fi
    done
}

NAME=$(pkg_field "$MANIFEST" name)
VERSION=$(pkg_field "$MANIFEST" version)
[ -n "$NAME" ] && [ -n "$VERSION" ] || die "无法从 $MANIFEST 读取 name 和 version"
TAG="v$VERSION"

cmd="${1:-}"
[ $# -eq 0 ] || shift
case "$cmd" in
    dev) cmd_dev ${1+"$1"} ;;
    patch) cmd_patch ;;
    unpatch) cmd_unpatch ;;
    publish) cmd_publish ;;
    push) cmd_push ;;
    release) cmd_release ;;
    status) cmd_status ;;
    *)
        sed -n '2,16s/^# \{0,1\}//p' "$0"
        exit 1
        ;;
esac
