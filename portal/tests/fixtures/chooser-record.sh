#!/bin/sh
# A file chooser that records what the portal handed it and then waits for the user, who never
# comes: into $FAKE_CHOOSER_DIR/<its pid>/ the request, its arguments, its working directory
# and its environment, then `ready`. It becomes a sleep, which has only the fds it inherited
# open, for the test to look at, and which SIGTERM ends.
dir="$FAKE_CHOOSER_DIR/$$"
mkdir "$dir"
cat > "$dir/request.json"
echo "$#" > "$dir/argc"
pwd -P > "$dir/cwd"
env > "$dir/env"
: > "$dir/ready"
exec sleep 60
