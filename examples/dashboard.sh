#!/bin/sh
W=$(curl -s --max-time 3 'wttr.in/?format=%C+%t' 2>/dev/null)
[ -n "$W" ] && echo "WEATHER  $W"
echo "UPTIME   $(uptime -p 2>/dev/null | sed 's/^up //')"
if command -v playerctl >/dev/null 2>&1; then
  S=$(playerctl status 2>/dev/null)
  [ -n "$S" ] && echo "MEDIA    $S $(playerctl metadata title 2>/dev/null) $(playerctl metadata artist 2>/dev/null)"
fi
echo "------------------------------"
cal -m
