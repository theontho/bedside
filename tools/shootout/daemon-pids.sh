#!/bin/sh
# Print "impl daemon PID" for every installed vitals daemon on this host
# (LaunchAgent com.theontho.vitals-<impl> on macOS, systemd user unit
# vitals-<impl>.service on Linux), for sample.py --roots.
for i in zig rs c cpp odin go nim swift objc py ts; do
  if [ "$(uname -s)" = Darwin ]; then
    pid=$(launchctl list "com.theontho.vitals-$i" 2>/dev/null | awk -F'= ' '/"PID"/ {gsub(/;/,"",$2); print $2}')
  else
    pid=$(systemctl --user show -p MainPID --value "vitals-$i.service")
  fi
  [ -n "$pid" ] && [ "$pid" != 0 ] && echo "$i daemon $pid"
done
