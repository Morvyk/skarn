#!/usr/bin/env bash
# Measures skarn-file-chooser against its budget (04 §15): the size of the release binary, the
# time from its start to the first frame, and a folder of 100 000 files.
#
#   file-chooser/bench-startup.sh [--runs N] [--files N] [--no-build] [--no-headless] [--scroll]
#
# Run it in a Wayland session, Skarn's to measure what the portal's dialogs cost there. The
# dialog opens --runs times (default 5) on a small folder with its startup trace on
# (SKARN_FC_TRACE_STARTUP=1), and each is closed once the trace has logged its first frame. Then
# it opens once on a folder of --files entries (default 100 000), whose resident memory is read
# from /proc once the folder is listed. --scroll leaves that dialog open to be scrolled by hand,
# and reads its memory until it is closed.
#
# Without a Wayland display the dialog starts against a socket that takes the connection and never
# answers (python3): everything up to the point where iced opens the window is measured, the first
# frame and the window's memory are not.
#
# The large folder is also measured without a window, unless --no-headless: the release build of
# the ignored test a_large_folder (src/main.rs) lists it with the dialog's scan and model, draws
# frames scrolling through it with the dialog's renderer, and checks the peak resident memory.
#
# The dialog's state goes to a temporary XDG_STATE_HOME, so the benchmark neither uses nor
# changes what the user's dialogs remember. Builds go to $CARGO_TARGET_DIR (default target/).
# The exit status is 1 when a number misses its budget.

set -euo pipefail

runs=5
files=100000
build=1
headless=1
scroll=0
while (($#)); do
    case $1 in
        --runs) runs=$2; shift ;;
        --files) files=$2; shift ;;
        --no-build) build=0 ;;
        --no-headless) headless=0 ;;
        --scroll) scroll=1 ;;
        -h | --help) sed -n '2,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) echo "unknown argument $1 (see --help)" >&2; exit 2 ;;
    esac
    shift
done

# The budgets (04 §15).
max_size=10        # MiB, stripped
max_first_frame=60 # ms, the median
max_rss=60         # MiB, with the large folder

root=$(cd "$(dirname "$0")/.." && pwd)
target=${CARGO_TARGET_DIR:-$root/target}
bin=$target/release/skarn-file-chooser
cargo=${CARGO:-cargo}
tmp=$(mktemp -d)
dialog=
mute=
failed=0

cleanup() {
    [[ -n $dialog ]] && kill "$dialog" 2>/dev/null
    [[ -n $mute ]] && kill "$mute" 2>/dev/null
    rm -rf "$tmp"
}
trap cleanup EXIT

# Prints "$1: $2 $4 (budget $3 $4)" and whether $2 is within the budget $3.
check() {
    if awk -v value="$2" -v limit="$3" 'BEGIN { exit !(value <= limit) }'; then
        echo "$1: $2 $4 (budget $3 $4): ok"
    else
        echo "$1: $2 $4 (budget $3 $4): OVER"
        failed=1
    fi
}

# The median of the numbers given.
median() {
    printf '%s\n' "$@" | LC_ALL=C sort -g | awk '{ value[NR] = $1 } END { print value[int((NR + 1) / 2)] }'
}

# A request to open files in the folder $1.
request() {
    printf '{"version":1,"kind":"open_file","options":{"current_folder":"%s"}}\n' "$1"
}

# Fills the folder $1 with $2 entries, as a_large_folder does: empty files of a few types, and
# a folder in a hundred.
fill() {
    mkdir -p "$1"
    (
        cd "$1"
        awk -v n="$2" 'BEGIN {
            split("txt png rs pdf tar.gz md", extension, " ")
            for (i = 0; i < n; i++)
                if (i % 100 != 0) printf "file-%06d.%s\n", i, extension[i % 6 + 1]
        }' | xargs -r touch
        awk -v n="$2" 'BEGIN { for (i = 0; i < n; i += 100) printf "folder-%06d\n", i }' | xargs -r mkdir
    )
}

# Starts the dialog on the folder $1 with its startup trace on; its log goes to $tmp/log.
start_dialog() {
    : >"$tmp/log"
    request "$1" | env -u WAYLAND_SOCKET "${display[@]}" XDG_STATE_HOME="$tmp/state" \
        SKARN_FC_TRACE_STARTUP=1 SKARN_FILE_CHOOSER_LOG=warn,skarn_file_chooser=info \
        "$bin" >/dev/null 2>"$tmp/log" &
    dialog=$!
}

# Waits up to $2 seconds for a line of the dialog's log that has $1. False if the dialog ended
# or the time ran out first.
await() {
    local deadline=$((SECONDS + $2))
    until grep -q -- "$1" "$tmp/log"; do
        if ! kill -0 "$dialog" 2>/dev/null || ((SECONDS > deadline)); then
            return 1
        fi
        sleep 0.02
    done
}

# Cancels the dialog as the portal does, with SIGTERM.
stop_dialog() {
    kill "$dialog" 2>/dev/null || true
    wait "$dialog" 2>/dev/null || true
    dialog=
}

# When the trace step $1 was done, in ms: its line reads "startup: $1 at <ms> ms".
step() {
    sed -n "s/.*startup: $1 at \([0-9.]*\) ms.*/\1/p" "$tmp/log" | head -n 1
}

# $1 of the dialog's /proc status, in MiB.
memory() {
    awk -v key="$1:" '$1 == key { printf "%.1f", $2 / 1024 }' "/proc/$dialog/status" 2>/dev/null
}

if ((build)); then
    echo "building the release binary..."
    (cd "$root" && "$cargo" build --release -p skarn-file-chooser)
fi

echo
echo "== size"
strip -o "$tmp/stripped" "$bin"
check "stripped binary" "$(awk -v bytes="$(stat -c %s "$tmp/stripped")" 'BEGIN { printf "%.2f", bytes / 1048576 }')" \
    "$max_size" MiB

echo
echo "== startup"
times=()
for _ in $(seq 20); do
    # In seconds, with the locale's decimal separator.
    start=${EPOCHREALTIME/,/.}
    "$bin" --version >/dev/null
    end=${EPOCHREALTIME/,/.}
    times+=("$(awk -v start="$start" -v end="$end" 'BEGIN { printf "%.2f", (end - start) * 1000 }')")
done
echo "process start and exit (--version, before main and after it): median $(median "${times[@]}") ms"

if [[ -n ${WAYLAND_DISPLAY:-} ]]; then
    window=1
    display=(WAYLAND_DISPLAY="$WAYLAND_DISPLAY")
    echo "on the Wayland display $WAYLAND_DISPLAY"
else
    window=0
    command -v python3 >/dev/null || { echo "no WAYLAND_DISPLAY and no python3: nothing to start the dialog against" >&2; exit 1; }
    mkdir -m 700 "$tmp/run"
    python3 -c '
import socket, sys
server = socket.socket(socket.AF_UNIX)
server.bind(sys.argv[1])
server.listen(16)
clients = []
while True:
    clients.append(server.accept()[0])
' "$tmp/run/wayland-mute" &
    mute=$!
    until [[ -S $tmp/run/wayland-mute ]]; do sleep 0.01; done
    display=(XDG_RUNTIME_DIR="$tmp/run" WAYLAND_DISPLAY=wayland-mute)
    echo "no Wayland display: up to the point where iced opens the window"
fi

fill "$tmp/small" 100
prepared=() fonts=() frames=()
for run in $(seq "$runs"); do
    start_dialog "$tmp/small"
    if ((window)); then
        await "startup: first frame" 10 || { cat "$tmp/log" >&2; exit 1; }
        await "startup: fonts loaded" 1 || true
    else
        # The dialog waits for the compositor now, with its fonts loading on the side.
        await "startup: dialog prepared" 10 && await "startup: fonts loaded" 10 || { cat "$tmp/log" >&2; exit 1; }
    fi
    stop_dialog
    prepared+=("$(step "dialog prepared")")
    fonts+=("$(step "fonts loaded")")
    line="run $run: request read $(step "request read"), dialog prepared ${prepared[-1]}, fonts loaded ${fonts[-1]}"
    if ((window)); then
        frames+=("$(step "first frame")")
        line+=", connected $(step connected), first folder listed $(step "first folder listed"), first frame ${frames[-1]}"
    fi
    echo "$line ms"
done
echo "dialog prepared: median $(median "${prepared[@]}") ms; fonts loaded: median $(median "${fonts[@]}") ms"
if ((window)); then
    check "first frame, median of $runs" "$(median "${frames[@]}")" "$max_first_frame" ms
else
    echo "first frame: not measured without a Wayland display"
fi

echo
echo "== a folder of $files entries"
fill "$tmp/large" "$files"
if ((window)); then
    start_dialog "$tmp/large"
    await "startup: first folder listed" 120 || { cat "$tmp/log" >&2; exit 1; }
    sleep 0.5
    echo "listed at $(step "first folder listed") ms, first frame at $(step "first frame") ms"
    rss=$(memory VmRSS) peak=$(memory VmHWM)
    echo "resident memory once listed: $rss MiB (peak $peak MiB)"
    if ((scroll)); then
        echo "scroll the list, then close the dialog..."
        while value=$(memory VmHWM) && [[ -n $value ]]; do
            peak=$value
            sleep 0.1
        done
        wait "$dialog" 2>/dev/null || true
        dialog=
    else
        stop_dialog
    fi
    check "peak resident memory of the dialog" "$peak" "$max_rss" MiB
else
    echo "the dialog's own memory: not measured without a Wayland display"
fi

if ((headless)); then
    echo "without a window (a_large_folder, release build):"
    status=0
    (cd "$root" && SKARN_FC_BENCH_DIR="$tmp/large" "$cargo" test --release -q -p skarn-file-chooser \
        --bin skarn-file-chooser bench::a_large_folder -- --ignored --exact --nocapture) >"$tmp/bench" 2>&1 ||
        status=$?
    sed -n '/^folder: /,/^resident memory/p' "$tmp/bench"
    if ((status)); then
        grep -A1 "panicked" "$tmp/bench" || tail -n 20 "$tmp/bench"
        failed=1
    fi
fi

exit "$failed"
