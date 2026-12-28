#!/bin/sh
set -eu
test "$2" = git@github.com
case "$3" in
  git-upload-pack*) exec git-upload-pack "$1" ;;
  git-receive-pack*) exec git-receive-pack "$1" ;;
  *) exit 1 ;;
esac
