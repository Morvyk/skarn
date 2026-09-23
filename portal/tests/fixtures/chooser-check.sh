#!/bin/sh
# The real file chooser in its check mode ($FAKE_CHOOSER_REAL): it reads, parses and sanitises
# the portal's request as it does for the dialog, and answers "cancelled" without a window.
# A request it cannot read would be response 2.
exec "$FAKE_CHOOSER_REAL" --check "$@"
