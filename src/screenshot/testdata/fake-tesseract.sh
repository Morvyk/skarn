#!/bin/sh
# A stand-in for tesseract (src/screenshot/ocr.rs tests): checks the arguments Skarn passes and
# the PGM on stdin, then prints fixed text the way tesseract does (a form feed ends the page).
set -eu
[ "$#" -eq 6 ] || { echo "expected 6 arguments, got $#: $*" >&2; exit 2; }
[ "$1" = stdin ] && [ "$2" = stdout ] && [ "$3" = -l ] && [ "$4" = eng ] && [ "$5" = --dpi ] && [ "$6" = 288 ] \
    || { echo "unexpected arguments: $*" >&2; exit 2; }
[ "${SKARN_OCR_TEST:-}" = set ] || { echo "the plan's environment is missing" >&2; exit 2; }
# The 3x2 image doubled is 6x4: an 11-byte header, then 24 bytes of pixels.
input=$(od -An -v -tx1 | tr -d ' \n')
header=$(printf 'P5\n6 4\n255\n' | od -An -v -tx1 | tr -d ' \n')
case "$input" in
    "$header"*) ;;
    *) echo "bad PGM header: $input" >&2; exit 2 ;;
esac
[ "${#input}" -eq $(( (11 + 24) * 2 )) ] || { echo "expected 35 bytes, got $(( ${#input} / 2 ))" >&2; exit 2; }
printf 'Hello from tesseract  \nsecond line\n\n\f'
