#!/bin/sh
# Cargo runs every binary through this script (`runner` in .cargo/config.toml). For Skarn itself it
# first builds the programs Skarn starts, xdg-desktop-portal-skarn, skarn-file-chooser, the panel's
# helper skarn-panel-helper and the authentication helper skarn-auth, with the same profile and
# target directory: Skarn looks for them next to its own binary, and a plain `cargo run --release`
# only builds the package it runs. When they are up to date this is a no-op. skarn-auth is built
# without its `test-seams` feature: only `make e2e-build` enables it.
#
# Everything else runs untouched: tests (their binaries are named skarn-<hash>), examples, the
# helpers themselves, Skarn's one-shot tools that never start a helper (--check-config reports a
# missing one rather than building it), and `msg`, which only talks to a running Skarn.
bin=$1

if [ "$(basename -- "$bin")" = skarn ]; then
    case "$2" in
        --test-renderer | --check-config | --ui-preview | --help | -h | msg) ;;
        *)
            # target/<profile>/skarn: the directory is the profile, except that dev builds go to
            # debug/. Custom profiles (`--profile release-dev`) have a directory of their name.
            profile=$(basename -- "$(dirname -- "$bin")")
            case "$profile" in
                debug) profile_args= ;;
                release) profile_args=--release ;;
                *) profile_args="--profile $profile" ;;
            esac
            manifest=${CARGO_MANIFEST_DIR:-$(dirname -- "$0")/..}/Cargo.toml
            # shellcheck disable=SC2086 # profile_args is zero, one or two words
            "${CARGO:-cargo}" build $profile_args --manifest-path "$manifest" \
                -p xdg-desktop-portal-skarn -p skarn-file-chooser -p skarn-panel-helper -p skarn-auth || exit
            ;;
    esac
fi

exec "$@"
