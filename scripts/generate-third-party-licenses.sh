#!/bin/sh
# Regenerate LICENSE and NOTICE for every published crate.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

crates="shaul-core shaul-http shaul-hub shaul-bt shaul-ed2k shaul-ftp shaul-hls shaul-dash shaul shaul-cli"
for crate in $crates; do
    printf 'Generating third-party licenses for %s\n' "$crate"
    cargo about generate \
        --manifest-path "crates/$crate/Cargo.toml" \
        --all-features \
        --locked \
        --fail \
        -c about.toml \
        -o "crates/$crate/NOTICE" \
        about.hbs

    # cargo-about copies license texts verbatim; some contain CRLF. Normalize
    # so the checked-in file matches on Windows and Linux.
    notice="crates/$crate/NOTICE"
    sed 's/\r$//' "$notice" > "$notice.tmp"
    mv "$notice.tmp" "$notice"
    cp LICENSE "crates/$crate/LICENSE"
done
