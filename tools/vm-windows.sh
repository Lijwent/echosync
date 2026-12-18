#!/usr/bin/env bash
# Drive the Windows test/build VM from here (see infra/windows-vm/README.md).
#
#   tools/vm-windows.sh provision [--check]   bring the VM to its declared state
#   tools/vm-windows.sh sync                  send the working tree (incl. uncommitted
#                                             and untracked files) to C:\dev\echosync-sync
#                                             (overwritten; C:\dev\echosync is a normal
#                                             clone for development on the VM, untouched)
#   tools/vm-windows.sh build [cargo args]    sync, then cargo build there
#                                             (default: --release -p echosync-cli)
#   tools/vm-windows.sh test [cargo args]     sync, then cargo test there
#   tools/vm-windows.sh ssh [command]         run a command in C:\dev\echosync-sync
#
# VM: ssh host alias in $VM (default vm-test-windows).
set -euo pipefail

VM=${VM:-vm-test-windows}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
REMOTE_ROOT='C:\dev'
REMOTE_REPO='C:\dev\echosync-sync'

quiet_ssh() { ssh -o LogLevel=ERROR "$VM" "$@"; }

provision() {
    local check=""
    [[ ${1:-} == --check ]] && check="-Check"
    quiet_ssh "if not exist $REMOTE_ROOT\\infra mkdir $REMOTE_ROOT\\infra"
    scp -q -o LogLevel=ERROR "$ROOT"/infra/windows-vm/{setup.ps1,configuration.winget} \
        "$VM:C:/dev/infra/"
    quiet_ssh "powershell -NoProfile -ExecutionPolicy Bypass -File $REMOTE_ROOT\\infra\\setup.ps1 $check"
}

# The working tree as a commit (tracked changes and untracked, non-ignored
# files included), without touching the index, HEAD or the stash.
snapshot() {
    local idx tree
    idx=$(mktemp)
    trap 'rm -f "$idx"' RETURN
    cp "$ROOT/.git/index" "$idx"
    GIT_INDEX_FILE=$idx git -C "$ROOT" add -A
    tree=$(GIT_INDEX_FILE=$idx git -C "$ROOT" write-tree)
    git -C "$ROOT" commit-tree "$tree" -p HEAD -m "vm snapshot $(date -Is)"
}

sync() {
    local commit bundle
    commit=$(snapshot)
    git -C "$ROOT" update-ref refs/vm/windows "$commit"
    bundle=$(mktemp --suffix=.bundle)
    # Everything the VM does not have yet (all of it the first time).
    local have
    have=$(quiet_ssh "cd /d $REMOTE_REPO && git rev-parse -q --verify refs/vm/base 2>nul" | tr -d '\r' || true)
    if [[ -n $have ]] && git -C "$ROOT" cat-file -e "$have^{commit}" 2>/dev/null; then
        git -C "$ROOT" bundle create -q "$bundle" "^$have" refs/vm/windows 2>/dev/null ||
            git -C "$ROOT" bundle create -q "$bundle" refs/vm/windows
    else
        git -C "$ROOT" bundle create -q "$bundle" refs/vm/windows
    fi
    scp -q -o LogLevel=ERROR "$bundle" "$VM:C:/dev/echosync.bundle"
    rm -f "$bundle"
    quiet_ssh "cd /d $REMOTE_REPO && git fetch -q $REMOTE_ROOT\\echosync.bundle +refs/vm/windows:refs/vm/base \
        && git -c advice.detachedHead=false checkout -q -f --detach refs/vm/base && git clean -q -fd"
    echo "synced $(git -C "$ROOT" rev-parse --short "$commit") (HEAD $(git -C "$ROOT" rev-parse --short HEAD) + working tree) to $VM:$REMOTE_REPO"
}

cmd=${1:-}
shift || true
case $cmd in
    provision) provision "$@" ;;
    sync) sync ;;
    build)
        sync
        [[ $# -eq 0 ]] && set -- --release -p echosync-cli
        quiet_ssh "cd /d $REMOTE_REPO && cargo build $*"
        ;;
    test)
        sync
        quiet_ssh "cd /d $REMOTE_REPO && cargo test $*"
        ;;
    ssh) quiet_ssh "cd /d $REMOTE_REPO && $*" ;;
    *) sed -n '2,14p' "$0"; exit 1 ;;
esac
