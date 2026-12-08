#!/bin/sh
# Print "impl daemon PID" for every installed vitals daemon on this host
# (LaunchAgent com.theontho.vitals-<impl> on macOS, systemd user unit
# vitals-<impl>.service on Linux; plain vitals for rs), for sample.py --roots.
# The rs daemon is vitals itself (com.theontho.vitals, vitals.service); a
# host not yet migrated still runs it as vitals-rs, which is tried next.
pid_of() {
  if [ "$(uname -s)" = Darwin ]; then
    launchctl list "com.theontho.$1" 2>/dev/null | awk -F'= ' '/"PID"/ {gsub(/;/,"",$2); print $2}'
  else
    systemctl --user show -p MainPID --value "$1.service" 2>/dev/null
  fi
}
for i in zig rs c cpp odin go nim swift objc py ts; do
  if [ "$i" = rs ]; then
    pid=$(pid_of vitals)
    { [ -n "$pid" ] && [ "$pid" != 0 ]; } || pid=$(pid_of vitals-rs)
  else
    pid=$(pid_of "vitals-$i")
  fi
  [ -n "$pid" ] && [ "$pid" != 0 ] && echo "$i daemon $pid"
done
