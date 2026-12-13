#!/bin/sh
# Open a Linux shell with this repo mounted at /src, or run a command:
#   dev/shell.sh                         interactive bash
#   dev/shell.sh -c 'CMD'                one command (output can be redirected)
. "$(dirname "$0")/common.sh"
if [ -t 0 ] && [ -t 1 ]; then TTY=-it; else TTY=-i; fi
run bash "$@"
