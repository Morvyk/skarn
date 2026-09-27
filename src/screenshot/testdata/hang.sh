#!/bin/sh
# Never finishes (src/screenshot/ocr.rs tests): the sleep keeps stdout open, so only killing the
# whole process group ends the run.
sleep 60
