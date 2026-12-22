# The logo

`logo.svg` is the logo; `logo-small.svg` is the simplified drawing for 32 pixels and below.
Both were drawn for this project and are under its licence (MIT OR Apache-2.0).

The PNG files are made from the small drawing with [resvg](https://github.com/linebender/resvg),
in this directory:

```sh
resvg -w 16 -h 16 logo-small.svg 16x16.png
resvg -w 24 -h 24 logo-small.svg 24x24.png
resvg -w 32 -h 32 logo-small.svg 32x32.png
```

The package and `dist/local.sh` install `logo.svg` and the three PNG files; `32x32.png` is also
the window icon of the editor and the chooser.
