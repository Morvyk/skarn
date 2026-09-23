#!/bin/sh
# A file chooser that returns URIs of no local file among two that are, and a filter the
# application never gave.
cat > /dev/null
printf '%s\n' '{"version":1,"response":0,"results":{"uris":["http://example.org/a","file://otherhost/etc/passwd","file:relative","file:///tmp/a%2Fb","file:///tmp/x?y","file:///tmp/one.txt","sftp://host/tmp/b","FILE://LOCALHOST/tmp/two%20%C3%A9.txt"],"current_filter":["Everything",[[0,"*"]]],"writable":true}}'
