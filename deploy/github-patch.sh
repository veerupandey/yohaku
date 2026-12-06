#!/bin/sh
set -eu
# The relay applies the patch and runs the configured check before publication.
grep -qm1 '^diff --git a/' "$1"
