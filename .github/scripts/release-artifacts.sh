# shellcheck shell=bash

check_platform_packages() (
  shopt -s nullglob
  local platforms=("$1"/*.tgz)
  if (( ${#platforms[@]} != 4 )); then
    echo '::error::Expected four staged platform npm packages.'
    exit 1
  fi
)

check_wrapper_package() (
  shopt -s nullglob
  local wrapper=("$1"/wrapper/*.tgz)
  if (( ${#wrapper[@]} != 1 )); then
    echo '::error::Expected one staged wrapper npm package.'
    exit 1
  fi
)
