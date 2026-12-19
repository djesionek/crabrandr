#!/bin/sh
sleep 1
xrandr --output DP-1 --mode 1920x1080 --pos 0x0 --gamma 1:1:1 --rotate sideways
xrandr --output HDMI-1 --auto --pos 1920x0; xrandr --frobnicate
xrandr --output DP-2 --mode 800x600 --rate fast --scale 0x2
echo "done
