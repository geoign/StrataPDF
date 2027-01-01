# Vendored crate patches

## mupdf 0.8.0 (AGPL-3.0)
- `src/device/native.rs`: `align_of::<max_align_t>()` replaced by `16`.
  bindgen on MSVC does not emit `max_align_t`, so upstream fails to compile on Windows.
- `src/text_page.rs`: `TextPage::as_raw()` exposes the `fz_stext_page` pointer so that
  structure and grid blocks (segmentation, table hunting) can be walked.
- `src/font.rs`: `Font::as_raw()` exposes the `fz_font` pointer (glyph names in the corpus tools).
- `src/font.rs`: `Font::name()` returns `Cow<str>` and replaces bytes that are not UTF-8 with
  U+FFFD instead of panicking. A PDF font name is bytes (Microsoft Publisher 2010 writes
  Japanese names such as "ＭＳ 明朝" in Shift_JIS), and MuPDF keeps only the first 31 bytes of
  a name, which can cut a UTF-8 character.
- `src/font.rs`: `Font::from_buffer_with_index()` makes a font on a shared `Buffer` without
  copying it, so the system font loader reads each font file once (`from_bytes_with_index`
  copies the whole file for every font dictionary of a document).
- `src/context.rs`: `raw_context()` exposes the calling thread's `fz_context` for direct FFI calls.
- `src/image.rs`: `Image::from_raw_keep()` wraps an image found in a structured-text page
  (used to save embedded images).
- `src/page.rs`: `Page::as_raw()`; `src/text_page.rs`: `TextPage::from_raw()`;
  `src/display_list.rs`: `DisplayList::from_raw()` made public. Reflow runs a page with a
  cookie through its own C shim (`crates/strata-core/src/page_run.c`) to stop a page that runs
  too long, and wraps the results.

## mupdf-sys 0.8.0 (AGPL-3.0): MuPDF 1.27.2 with security fixes
Not vendored here (MuPDF is about 65 MB): `Cargo.toml` patches it to branch
`strata/v0.8.0-security` of https://github.com/geoign/mupdf-rs, pinned by commit.
No mupdf-sys release carries MuPDF 1.28, which has the fixes below.
- 9013e3d: the MuPDF submodule is replaced by the files of the published crate, byte for byte
  (`.gitattributes` keeps their line endings), so the git dependency builds without
  MuPDF's third-party submodules.
- 682584e: `source/fitz/draw-unpack.c` and `source/pdf/pdf-image.c` get the image size checks
  of upstream a26f0142, ed461a8e and a08c5ee1 (Bug 708990, CVE-2026-3308: an image row's
  stride could overflow an int and leave a heap buffer too small for the row), with the
  checked arithmetic of later MuPDF written out. `source/pdf/pdf-xref.c` gets upstream
  3984925b (Bug 709768, CVE-2026-112036: a double free in `free_char_list`).
- 8ac5814: `thirdparty/brotli` (upstream commit 12203bb, between 1.1.0 and 1.2.0) gets upstream
  b418fa8, the fix of CVE-2026-111497 released in brotli 1.2.1 and MuPDF 1.28.6: a crafted
  stream could make the decoder write out of bounds. A PDF reaches it through the
  `BrotliDecode` filter. `crates/strata-core/tests/brotli.rs` fails without it.
- d6fae7e (ours, not upstream): `source/fitz/filter-brotli.c` ends a truncated brotli stream with
  a warning and what was decoded, as the flate filter does. Upstream (1.28.7, and master on
  2026-12-22) loops for ever there, so a cut-off PDF froze the program. When MuPDF is updated,
  check whether upstream has fixed it before the patch is dropped.
- ea1db1b: `thirdparty/lcms2` (lcms2mt, from lcms2 2.16) gets upstream da6110b and e0641b1, the
  fix of CVE-2026-41254 released in lcms2 2.19 and present in MuPDF 1.28.7: `CubeSize` checked
  for an overflow after multiplying, so a colour table could be allocated too small and read far
  past its end. MuPDF takes profiles of up to four channels, whose own tables cannot overflow,
  but a floating-point tag (`D2Bx`) may widen them to five first, so a PDF reaches it all the
  same. `crates/strata-core/tests/icc.rs` crashes without it.
- lcms2 6a68601 (`ParseCube`, an overflow when reading a .cube file) does not apply: MuPDF
  never reads such files.
- CVE-2026-92413 (`pdf_open_filter`) does not apply: 1.27.2 cannot open external streams.
- CVE-2026-25556 is already fixed in the packaged 1.27.2. CVE-2026-7233 (CFF font subsetting)
  is not, but StrataPDF never calls `pdf_subset_fonts`.
- Checked: 255 pages (30 random papers with 13 one-bit images, and a generated PDF with 1-, 2-,
  4- and 16-bit, indexed, colour-key and image-mask images) render pixel for pixel as before.
- Drop the patch when a mupdf-sys release brings MuPDF 1.28 or later; that update also needs
  `vendor/mupdf-include` and `features.c` brought in line, and a check of the text view,
  because 1.28 splits lines differently.
