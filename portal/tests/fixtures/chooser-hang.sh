#!/bin/sh
# A file chooser that hangs and ignores SIGTERM, as does a process it started: only SIGKILL to
# its process group ends them. Their pids go to $FAKE_CHOOSER_DIR/<its pid>.pids.
cat > /dev/null
trap '' TERM
sleep 60 &
echo "$$ $!" > "$FAKE_CHOOSER_DIR/$$.tmp"
mv "$FAKE_CHOOSER_DIR/$$.tmp" "$FAKE_CHOOSER_DIR/$$.pids"
exec sleep 60
