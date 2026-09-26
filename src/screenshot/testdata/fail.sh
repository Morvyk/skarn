#!/bin/sh
# Fails as tesseract does without the language data (src/screenshot/ocr.rs tests).
cat > /dev/null
echo "" >&2
echo "Failed loading language 'xyz'" >&2
echo "Tesseract couldn't load any languages!" >&2
exit 1
