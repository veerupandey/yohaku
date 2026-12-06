#!/bin/sh
set -eu
# A slideshow can arrive as a PDF. Check that it can be opened and has pages.
if [ "$(head -c 5 -- "$1")" = '%PDF-' ]; then
    info=$(LC_ALL=C pdfinfo "$1")
    printf '%s\n' "$info" | grep -Eq '^Pages:[[:space:]]*[1-9][0-9]*[[:space:]]*$'
    exit
fi
# Photos, animation, and video expose a video stream to FFmpeg.
lib="/usr/lib/$(uname -m)-linux-gnu"
LD_LIBRARY_PATH="$lib/blas:$lib/lapack" \
    ffprobe -v error -select_streams v:0 -show_entries stream=codec_type -of csv=p=0 "$1" | grep -qx video
