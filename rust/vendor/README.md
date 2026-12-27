Patched third-party crates, wired in through `[patch.crates-io]` in `rust/Cargo.toml`.

- `fff-notify-debouncer-full`: targets notify 9.0.0 (see the patch comment in `Cargo.toml`).
- `gpui-pre-wgpu` 0.3.16 (the Linux text system): `load_family` skips the Latin `m` check for
  user fallback faces, so a colour emoji font can sit in a font's fallback list. Without it the
  face is dropped and cosmic-text's Unix list picks DejaVu Sans (monochrome) for emoji.
  A font with the made-up feature `wpix` has each letter's advance rounded to whole pixels, as
  Chromium does on a display with a scale of 1. Without it a line of 12px text is 1.4 % wider than
  the web's and breaks in other places. `prefs::font_features` sets it. Fixed-width faces of the
  system keep their own advance, as in Chromium. The made-up feature `trak` is CSS's
  `letter-spacing`, which GPUI lacks (`prefs::letter_spacing`), and an italic text in a family
  without an italic face, such as the web's Inter, is drawn with the upright one leaning.
  Dashed borders have Chromium's dashes, which are longer than GPUI's.
  A shadow with a negative blur radius blurs everything painted before it, the web's
  `backdrop-filter: blur()` over the whole window (`Window::paint_backdrop_blur` in `gpui-pre`).
  It is a shadow and not a new primitive because the renderers of the other platforms are not
  vendored and match on every kind; they draw nothing for it. A scene without one takes the same
  path as before and holds no extra texture.
- `gpui-base` 0.13.0 (the markdown text view), without its tests and benches: a `RangeHighlight`
  can set the colour of the text it covers (`ink`), and `RenderedText::runs` gives the stretches a
  phrase can be read across. Both are for find in a thread, whose matches have their own text
  colour in the web app and never cross a paragraph or table cell.
  A text input can draw ranges in another font family (`set_font_families`), wrapped as drawn: the
  composer shows code as it is typed.
  Lines of text are as far apart as the line height says, not a rounded one, and a line with
  inline code is taller by as much as in a browser.
  A text input can keep room above lines that is not whole rows high (`set_line_gaps`): the
  margins of lists in the composer.
  The spaces a row ends with hang, as below.
  A `RangeHighlight` can underline its text, for the word being read aloud.
  Text on an opaque selection is white, as in a browser; code editors tint it as before.
- `gpui-pre` 0.3.16 (GPUI itself), without its examples, tests and benches: a space at the end of a
  wrapped line hangs, as in a browser. GPUI moved the last word of a line to the next one when only
  the space after it was too wide, and began the line with the space if there was no other word. A
  line is centred without that space. `Window::with_selected_text` paints the glyphs of some
  areas in another colour. Layout keeps fractions of a pixel in paddings, gaps, sizes and line
  heights and rounds only the edges it paints, as a browser does; upstream rounds each length. Halves round up
  and borders down, as in a browser; upstream rounds both halves toward zero. The last line of a clamped text breaks between words before
  its ellipsis.
- `alsa-sys` 0.4.0 (declarations of ALSA's functions, below `cpal`): `libasound.so.2` is opened
  when a function of it is first called, not when the program starts. Without it every function
  answers "no such device", so the desktop app starts and says that there is no microphone.
  `src/generated.rs` is upstream's with each declaration put into the macro of `src/load.rs`; the
  functions with `...` arguments are left out.
