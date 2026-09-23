#!/bin/sh
# A file chooser whose first line is no response. The first complete line is the answer, so
# the success after it does not count.
cat > /dev/null
printf '%s\n' 'this is no response'
printf '%s\n' '{"version":1,"response":0,"results":{"uris":["file:///tmp/a"]}}'
