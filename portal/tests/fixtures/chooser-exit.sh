#!/bin/sh
# A file chooser that fails: half a line, and a non-zero exit.
cat > /dev/null
printf '%s' '{"version":1,"response":0,"results":{"uris":["file:///tmp/a"]}}'
exit 1
