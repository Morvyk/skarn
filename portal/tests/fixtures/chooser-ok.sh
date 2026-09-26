#!/bin/sh
# A file chooser whose user chose: two files (the second named in a byte that is not UTF-8,
# the first with a host of localhost), the tests' choices with a value of a choice nobody
# offered and a second value of one, the tests' first filter, and writable. It reads the
# request to its end first, as the chooser does, into $FAKE_CHOOSER_DIR/request.json when set.
if [ -n "$FAKE_CHOOSER_DIR" ]; then
    cat > "$FAKE_CHOOSER_DIR/request.json"
else
    cat > /dev/null
fi
printf '%s\n' '{"version":1,"response":0,"results":{"uris":["file://localhost/tmp/skarn%20test/a%20b.png","file:///tmp/%FF.bin"],"choices":[["encoding","utf8"],["reencode","true"],["unknown","x"],["encoding","latin15"]],"current_filter":["Images",[[0,"*.png"],[1,"image/*"]]],"writable":true}}'
