#!/bin/sh
# Laptop panel plus two external monitors, written the way a layout editor would.
xrandr --output eDP-1 --mode 1920x1080 --pos 0x1440 --rotate normal \
  --output 'DP-1' --primary --mode 2560x1440 --rate 59.95 --pos 1920x0 --rotate normal \
  --output "HDMI-1" --mode 1080x1920 --pos 4480x0 --rotate left --reflect x --scale 1.5x1.5 \
  --output DP-2 --off
