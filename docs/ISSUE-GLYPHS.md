# Issue: icons and rounded corners look different in bebo

Status: fixed on 2026-12-22 (see section 29 of `docs/PLAN.md`). Found on 2026-12-22 on Windows 11, bebo at commit `358cfb0`, with the terminal font `SF Mono`.

A terminal app that uses Nerd Font icons or rounded boxes looks wrong in bebo.
The app sends correct characters. bebo selects the wrong glyphs, or draws another shape.

**Goal:** the test in [Reproduce](#reproduce) shows the same icons and shapes in bebo as in a terminal with a Nerd Font.

| # | Problem | Cause |
|---|---------|-------|
| 1 | Some icons show a wrong picture | Two other fonts use the same private codes |
| 2 | Some icons show nothing | bebo loads no font that has them |
| 3 | Rounded corners are square | `cell_shape` draws them as square corners |

Ligatures are not a bebo fault. See [Not a fault: ligatures](#not-a-fault-ligatures).

## Reproduce

Run this in bebo (PowerShell):

```powershell
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$codes = [ordered]@{
  'left round cap'  = 0xE0B6; 'right round cap' = 0xE0B4; 'git branch' = 0xE0A0
  'postgres' = 0xE76E; 'mysql' = 0xE704; 'redis' = 0xE76D
  'docker' = 0xF308; 'cubes' = 0xF1B3; 'folder' = 0xF07B; 'search' = 0xF002
}
$codes.GetEnumerator() | ForEach-Object { '{0} |{1}| U+{2:X4}' -f $_.Key.PadRight(16), [char]$_.Value, $_.Value }
[char[]](0x256D,0x2500,0x2500,0x256E) -join ''
[char[]](0x2502,0x20,0x20,0x2502) -join ''
[char[]](0x2570,0x2500,0x2500,0x256F) -join ''
```

| Characters | Correct | bebo now |
|------------|---------|----------|
| U+E0B6, U+E0B4 | round ends of a label | a plus sign and a star |
| U+E76E (PostgreSQL) | elephant | hourglass with a gear |
| U+E704 (MySQL) | dolphin | podium |
| U+F308, U+F1B3, U+F07B, U+F002 | Docker, cubes, folder, search | nothing |
| U+256D to U+2570 | rounded corners | square corners |

The bebo results for U+E0A0 and U+E76D were not seen on the screen. The Lucide font has a glyph for both codes.

## Cause 1: other fonts use the same private codes

Unicode gives no meaning to the codes U+E000 to U+F8FF (the Private Use Area). Each font can use them for its own pictures.

If the terminal font does not have a character, `cosmic-text` looks in the other loaded fonts, in this order:

1. The fonts for the script of the character. Private codes have no script font.
2. The common fonts: Segoe UI, Segoe UI Emoji, Segoe UI Symbol, Segoe UI Historic.
3. All other loaded fonts.

`load_fonts` in `src/render.rs` loads two fonts that have their own pictures at Nerd Font codes:

- **Segoe UI Symbol** (`seguisym.ttf`) has glyphs at U+E0B4 and U+E0B6. These are the star and the plus sign.
- **Lucide** has the icons of the bebo interface. It uses U+E000 to U+E856, so step 3 finds it for terminal text.

Lucide must be only for `Font::Icon`. Now, nothing stops it as a fallback font for `Font::Mono`.

## Cause 2: no Nerd Font is loaded

On Windows, `load_fonts` loads a short list of fonts. The list has no Nerd Font, so the codes from U+F000 have no glyph.
This is also true if a Nerd Font is installed on the PC.

Other terminals (Ghostty, WezTerm, kitty) have a built-in symbol font, so icons work there with any terminal font.

`Gpu::families` loads all system fonts, for example for the font list in the settings.
After that, step 3 has more fonts to select from. So the same icon can look different before and after. This is from the code, and is not tested.

## Cause 3: rounded corners

`BOX_ARMS` in `src/ui.rs` has the same arms for U+256D and U+250C, and for the other three corners.
`cell_shape` draws only straight arms. `docs/PLAN.md`, section 27, records this as a decision.

## Fix

The final code is different from the plan below in these points:

- **Font selection.** bebo has no `Fallback` type. `icon_font` in `src/render.rs` selects the font of each private code: the terminal font, then the symbol font.
  The `Fallback` plan does not work for a text weight that is not 400: `cosmic-text` then skips the common fonts, and Segoe UI Symbol is first again.
- **Icon size.** An icon of the symbol font is one em wide, which is more than a cell. bebo makes it one cell wide, or 1.5 cells if the next cell is blank.
- **Unknown codes.** A private code that the two fonts do not have shows the replacement character (U+FFFD).
- **Curves.** The rounded corners and the label ends use the same pixel loop (`fill` in `cell_shape`).

### Step 1: use the correct font for icons

1. Add `SymbolsNerdFontMono-Regular.ttf` to `assets/fonts`, with its license. Get it from the Nerd Fonts release `NerdFontsSymbolsOnly`.
2. Load it in `load_fonts` with `include_bytes!`, as for Geist. Read the family name from the file.
3. Write a type that implements `glyphon::cosmic_text::Fallback`, with these rules:
   - `common_fallback`: the Nerd Font symbols first, then the list of `PlatformFallback`.
   - `forbidden_fallback`: `lucide`, and the list of `PlatformFallback`.
   - `script_fallback`: the same as `PlatformFallback`.
4. Use `FontSystem::new_with_locale_and_db_and_fallback` in place of `new_with_locale_and_db`.

The terminal font stays first. So a user with a patched Nerd Font sees the icons of that font.
`forbidden_fallback` applies only to step 3 of the search. So `Family::Name("lucide")` for `Font::Icon` still works.

Check these points:

- The trait uses the type `unicode_script::Script`, so bebo can need `unicode-script` as a direct dependency.
- The interface text uses the same `FontSystem`. Make sure that it looks the same as before.
- The symbol font also has some codes outside the private area. Make sure that emoji and usual symbols do not change.
- Measure the file size of `bebo.exe` and the start time before and after. The start time has a budget.

### Step 2: draw the round and pointed label ends

A font glyph often does not fill the cell, so a gap shows between the end and the label.
Draw U+E0B0 to U+E0B7 in `cell_shape`, as for the box characters. The full shapes are U+E0B0, U+E0B2, U+E0B4 and U+E0B6. The other four are only lines.

### Step 3: draw rounded corners

Put this in `cell_shape`, before the comment "Light and heavy arms":

```rust
    // Rounded corners: a quarter of a circle between the two arms. The pixels at its edge are a mix of the two colors.
    if (0x256d..=0x2570).contains(&code) {
        // The middle of each line is the same as for a straight line, so the corner joins the cells next to it.
        let (mx, my) = (start(cx, t) + t / 2.0, start(cy, t) + t / 2.0);
        let (sx, sy) = (if right == 1 { 1.0 } else { -1.0 }, if down == 1 { 1.0 } else { -1.0 });
        let r = (x1 - mx).min(mx - x0).min(y1 - my).min(my - y0);
        for row in 0..(y1 - y0) as i32 {
            for col in 0..(x1 - x0) as i32 {
                let (px, py) = (x0 + col as f32, y0 + row as f32);
                // The middle of the pixel, seen from the middle of the lines, with the arms to the right and down.
                let (dx, dy) = ((px + 0.5 - mx) * sx, (py + 0.5 - my) * sy);
                let distance = match (dx >= r, dy >= r) {
                    (true, true) => continue,
                    (true, false) => dy.abs(),
                    (false, true) => dx.abs(),
                    (false, false) => ((dx - r).hypot(dy - r) - r).abs(),
                };
                let cover = (t / 2.0 + 0.5 - distance).clamp(0.0, 1.0);
                if cover > 0.05 {
                    rect(px, py, px + 1.0, py + 1.0, mix(bg, fg, cover));
                }
            }
        }
        return true;
    }
```

This code was tested in a small program with a copy of `cell_shape`, not in bebo.
The corners joined the lines next to them at six cell sizes, from 7 x 15 to 18 x 38 pixels.

Then change two texts that say "square corners": the comment above `BOX_ARMS`, and section 27 of `docs/PLAN.md`.

## Tests

Add these to the unit tests:

- For U+E76E and U+E0B4 in `Font::Mono` with a font without icons, the glyph comes from the symbol font, not from Lucide or Segoe UI Symbol.
- `Font::Icon` still uses Lucide.
- Each rounded corner has pixels at the same edges as the straight lines, and no pixel where the two lines cross.

## Done when

- [x] The script in [Reproduce](#reproduce) shows the "Correct" column, with `SF Mono` and with a Nerd Font.
- [x] The result is the same after you open the font list in the settings (unit test: all system fonts are loaded).
- [x] Boxes have no gaps at 100%, 150% and 200% display scale (tested with the font sizes 15, 22 and 30, not with the display scale).
- [x] LazyVim still looks correct (see section 27 of `docs/PLAN.md`).
- [x] The bebo interface icons did not change.
- [x] The start time does not change: first frame at 442 ms, 430 ms before (median of 9 starts, the ranges overlap). The 100 ms budget failed before this change too.

## Not a fault: ligatures

bebo shapes each run of ASCII text with `Shaping::Advanced`, so the font can draw ligatures such as `->`.
`SF Mono` has no ligatures. JetBrains Mono NL, the default font of bebo, also has none ("NL" means "no ligatures").
To see ligatures, select a font that has them, for example JetBrainsMono Nerd Font. Seen on the screen: JetBrainsMono Nerd Font shows them.
