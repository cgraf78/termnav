#!/usr/bin/env bash
# Advertise a managed native frontend attachment from the outer terminal, not from
# an inner pane that might also be displayed by a different attached client.

marker=TERMNAV_HERDR_TABS
capability='# termnav-herdr-native-tabs-v1'
config_dir=herdr
if [[ ${1:-} == --hc ]]; then
  shift
  marker=TERMNAV_HC_TABS
  capability='# termnav-hc-native-tabs-v1'
  config_dir=hc-tui
fi

if [[ ! -t 0 || ! -t 1 || -n ${TMUX:-}${STY:-}${HERDR_ENV:-}${HERDR_PANE_ID:-}${HC_TERMINAL_ID:-}${HC_TERMINAL_SOCKET:-} ]]; then
  exec "$@"
fi
case ${TERM:-} in
  '' | dumb | tmux* | screen*) exec "$@" ;;
esac

# The provider embeds this capability in the same profile as the aliases.
# Existing unmanaged and older configurations must keep the outer key path.
config=${HERDR_CONFIG_PATH-${XDG_CONFIG_HOME-${HOME}/.config}/$config_dir/config.toml}
if [[ ! -f $config ]] || ! grep -Fqx -- "$capability" "$config" 2>/dev/null; then
  exec "$@"
fi

# Background jobs can inherit both tty descriptors. Only the process group
# receiving input may mark the pane, so a later fullscreen app never inherits
# a marker published by a background DS launch.
owns_tty() {
  local record pgid tty_pgid _state _ppid _session _device
  if [[ -r /proc/$$/stat ]]; then
    # Minimal Linux may have no ps or one without terminal-group fields.
    # Skip through comm's closing parenthesis, then read pgrp and tpgid.
    record=$(<"/proc/$$/stat") || return 1
    read -r _state _ppid pgid _session _device tty_pgid _ <<<"${record##*) }" || return 1
  else
    record=$(LC_ALL=C ps -o pgid= -o tpgid= -p "$$" 2>/dev/null) || return 1
    read -r pgid tty_pgid <<<"$record" || return 1
  fi
  [[ $pgid =~ ^[1-9][0-9]*$ && $pgid == "$tty_pgid" ]]
}
owns_tty || exec "$@"

# shellcheck source=wezterm-vars.sh disable=SC1091
. "${BASH_SOURCE[0]%/*}/wezterm-vars.sh" || exec "$@"

# Keep the client in our foreground process group. A supervisor can also
# signal just this PID, in which case the client still needs to restore its PTY
# before we clear the marker. Bash's `wait` returns early to run these traps.
child=
pending=
interruptions=0
forward() {
  interruptions=$((interruptions + 1))
  if [[ -n $child ]]; then
    kill -s "$1" "$child" 2>/dev/null || true
  else
    pending=$1
  fi
}
trap 'forward HUP' HUP
trap 'forward INT' INT
trap 'forward QUIT' QUIT
trap 'forward TERM' TERM
trap 'termnav_wezterm_set_user_var "$marker" "" /dev/tty raw 2>/dev/null || true' EXIT
if ! termnav_wezterm_set_user_var "$marker" true /dev/tty raw; then
  exec "$@"
fi

# Disable shell job control so Bash does not create a new background group.
# Restore the INT/QUIT dispositions and PTY input Bash changes for `&` jobs.
set +m
(
  trap - INT QUIT
  exec "$@"
) <&0 &
child=$!
if [[ -n $pending ]]; then
  forward "$pending"
fi
while :; do
  before=$interruptions
  wait "$child"
  result=$?
  if ((before == interruptions)); then
    exit "$result"
  fi
done
