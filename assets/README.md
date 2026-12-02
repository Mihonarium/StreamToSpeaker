# Brand assets

The mark is **geometry, not pixels**: `brand/generate.py` writes the SVGs, and
every raster below is rendered from one of them. Colours, stroke weight and the
arc set are parameters in that file — change them there, never in a bitmap.

## The two faces of the mark

**The brand mark** (`brand/app-brand.svg`, coral arcs) is what the exe, the
installer, the shortcuts and the app's windows wear. It never reports a state.

**The icon by the clock** (`brand/panel-tray-*.svg`) keeps the same shape and
says where the sound is with the colour of its arcs: ink while the sound is on
this PC, green while a speaker is the place. An amber badge with "!" means
something needs a look. Shape is what makes an icon recognisable; colour is
what still reads at 16 px, so the badge differs from the arcs in shape as well
as colour. Each picture comes in a version for a light taskbar and one for a
dark one, where the ink turns light and the green brighter.

Every icon is transparent, which fixes the ink. White would disappear in
Explorer and the installer; the brand indigo would disappear on a dark
taskbar. `#545cc4` is the mid-tone that survives white, Explorer grey, mid
grey, taskbar dark and black alike.

## Files

| file | used by |
| --- | --- |
| `StreamToSpeaker.ico` | the exe resource (`service/build.rs`), the installer's `SetupIconFile`, and every shortcut — rendered from `brand/app-brand.svg` |
| `window-brand-64.rgba` | the title bars and taskbar buttons of the app's windows (`service/src/shell/mod.rs`) — rendered from `brand/app-brand.svg` |
| `panel-tray/*-32.rgba` | the icon by the clock (`service/src/shell/icons.rs`): `pc-*` or `speaker-*`, `-none-` or `-attention-` (the amber "!"), `-light` or `-dark` for the taskbar. The small mark in the pop-ups by the clock (in the text's colour) and in the window's bottom line (in the accent colour) is `speaker-none-light`'s three-arc shape. Rendered from `brand/panel-tray-*.svg` |
| `banner.gif` | the README header |
| `brand/*.svg` | the sources of the rasters above |
| `brand/reference.png` | the concept art the geometry is fitted to |

`generate.py` also writes pictures that nothing in the app shows: the
`connecting-*` and `*-failure-*` members of the panel-tray set (they have
rasters in `panel-tray/` too), and `brand/app-{idle,standby,live}.svg` and
`brand/tray-{idle,standby,live}.svg`.

The `.rgba` files are raw pixels, which is exactly what `egui::IconData` and
`Icon::from_rgba` want — shipping PNGs instead would mean carrying an image
decoder in the binary to load a few small bitmaps.

## Regenerating

```
python3 assets/brand/generate.py        # SVGs
```

The geometry in `generate.py` is fitted to `brand/reference.png`, not chosen
by hand. To re-derive it — after changing the reference, or to check the
committed numbers are still the best ones:

```
CHROME=/path/to/chrome node assets/brand/fit.mjs           # search
CHROME=/path/to/chrome node assets/brand/fit.mjs --score   # score what ships
```

Rasters are produced by rendering those SVGs at each size and writing the
`.ico` and `.rgba` files. Any SVG renderer that draws the geometry exactly as
authored will do.

The icon by the clock was rendered with `rsvg-convert -w 32 -h 32` and its
pixels written out unchanged (straight alpha, RGBA order).
