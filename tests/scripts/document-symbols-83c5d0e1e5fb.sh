add_log_entry() {
  local log_level=info
  if test "$1"; then
    log_level=warning
  else
    log_level=error
  fi
}