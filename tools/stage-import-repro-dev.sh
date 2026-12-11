#!/usr/bin/env bash
set -euo pipefail

[[ $# -eq 2 && ( $1 == base || $1 == run ) ]] ||
    { printf 'Usage: %s base|run NEW_KIT_DIRECTORY\n' "$0" >&2; exit 2; }
mode=$1
repo=$(realpath -- "$(dirname -- "${BASH_SOURCE[0]}")/..")
mkdir -- "$2"
kit=$(realpath -e -- "$2")

snapshot() {
    local checkout=$1 archive=$2
    shift 2
    (
        cd -- "$checkout"
        git ls-files -z --cached --others --exclude-standard -- "$@" |
            while IFS= read -r -d '' path; do
                if [[ -f $path || -L $path ]]; then
                    printf '%s\0' "$path"
                fi
            done |
            tar --create --file="$archive" --null --no-recursion --files-from=-
    )
}

if [[ $mode == run ]]; then
    snapshot "$repo" "$kit/compressfs.tar" Cargo.toml Cargo.lock Makefile README.md LICENSE \
        .cargo format kernel src tests docs tools
    install -m755 "$repo/tools/start-import-repro-guest.sh" "$kit/start-import-repro-guest.sh"
    (cd -- "$kit" && sha256sum compressfs.tar start-import-repro-guest.sh > SHA256SUMS)
else
    zstdio=${ZSTDIO_SOURCE:-"$HOME/libzstdio"}
    packed=${PACKED_IMAGE:-"$repo/compressfs-packed.cfs"}
    snapshot "$zstdio" "$kit/libzstdio.tar" CMakeLists.txt LICENSE.md README.md build.sh \
        include src tests tools ':(exclude)tools/**/__pycache__/**' ':(exclude)tools/__pycache__/**'
    install -m644 "$zstdio/exec.sh" "$kit/exec.sh"
    install -m644 "$repo/"{Cargo.toml,Cargo.lock} "$kit/"
    install -m755 "$repo/tools/"{provision-import-repro-guest,start-import-repro-guest,prepare-import-repro-guest,run-import-repro-guest,restore-import-repro-target}.sh "$kit/"
    cp --reflink=auto --sparse=always -- "$packed" "$kit/compressfs-packed.cfs"
    (cd -- "$kit" && sha256sum libzstdio.tar exec.sh Cargo.toml Cargo.lock > SHA256SUMS)
fi
printf '%s kit: %s\n' "$mode" "$kit"
