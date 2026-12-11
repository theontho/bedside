#!/bin/sh
# Print "impl daemon PID" for every installed vitals daemon on this host
# (LaunchAgent com.theontho.vitals-<impl> on macOS, systemd user unit
# vitals-<impl>.service on Linux), for sample.py --roots. rs is vitals-rs
# (testlangs/rust); the repository root's program is not part of the set.
pid_of() {
  if [ "$(uname -s)" = Darwin ]; then
    launchctl list "com.theontho.$1" 2>/dev/null | awk -F'= ' '/"PID"/ {gsub(/;/,"",$2); print $2}'
  else
    systemctl --user show -p MainPID --value "$1.service" 2>/dev/null
  fi
}
for i in zig rs c cpp odin go nim swift objc py ts java cs kt ktjvm lisp; do
  pid=$(pid_of "vitals-$i")
  [ -n "$pid" ] && [ "$pid" != 0 ] && echo "$i daemon $pid"
done
