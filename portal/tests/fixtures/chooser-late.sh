#!/bin/sh
# A file chooser whose answer, "cancelled", races with its parent window's going away: it
# writes it as SIGTERM arrives. $FAKE_CHOOSER_DIR/<its pid>.ready says that it waits.
cat > /dev/null
trap 'printf "%s\n" "{\"version\":1,\"response\":1}"; exit 0' TERM
sleep 60 &
: > "$FAKE_CHOOSER_DIR/$$.ready"
wait $!
