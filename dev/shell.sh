#!/bin/sh
# Open a Linux shell with this repo mounted at /src.
. "$(dirname "$0")/common.sh"
TTY=-it run bash
