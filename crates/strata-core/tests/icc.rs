//! The colour engine bundled with MuPDF (lcms2mt), reached through an `ICCBased` colour space
//! of a PDF. Guards the backport of CVE-2026-41254 (see vendor/PATCHES.md): the fix is in a
//! fork of mupdf-sys, where an update of the fork could lose it unnoticed.
//!
//! MuPDF takes profiles of up to four channels, and a table of four dimensions cannot
//! overflow 32 bits. The floating-point tags of a version 4 profile can: their steps may turn
//! three channels into five before the table.

use mupdf::{Colorspace, Document, Matrix};

fn be32(v: impl IntoIterator<Item = u32>) -> Vec<u8> {
    v.into_iter().flat_map(u32::to_be_bytes).collect()
}

fn floats(v: impl IntoIterator<Item = f32>) -> Vec<u8> {
    be32(v.into_iter().map(f32::to_bits))
}

/// An RGB profile that turns every colour into the middle of a table with five inputs, `dims`
/// points along them and `entries` points in the file, all of them the XYZ colour `value`.
fn profile(dims: [u8; 5], entries: usize, value: [f32; 3]) -> Vec<u8> {
    // A matrix from three channels to five: no coefficients, only the offsets.
    let mut matrix = b"matf\0\0\0\0\0\x03\0\x05".to_vec();
    matrix.extend(floats([0.0; 15]));
    matrix.extend(floats([0.5; 5]));
    let mut table = b"clut\0\0\0\0\0\x05\0\x03".to_vec();
    table.extend(dims);
    table.extend([0; 11]);
    table.extend(floats(std::iter::repeat_n(value, entries).flatten()));

    let (first, second) = (32, 32 + matrix.len() as u32);
    let mut steps = b"mpet\0\0\0\0\0\x03\0\x03".to_vec();
    steps.extend(be32([2, first, matrix.len() as u32, second, table.len() as u32]));
    steps.extend(matrix);
    steps.extend(table);

    // The same steps for each rendering intent.
    let tags = [b"D2B0", b"D2B1", b"D2B2", b"D2B3"];
    let at = 128 + 4 + 12 * tags.len() as u32;
    let mut p = be32([at + steps.len() as u32, 0, 0x0430_0000]);
    p.extend(b"mntrRGB XYZ ");
    p.extend([0; 12]); // date
    p.extend(b"acsp");
    p.resize(68, 0);
    p.extend(be32([0xF6D6, 0x1_0000, 0xD32D])); // D50
    p.resize(128, 0);
    p.extend(be32([tags.len() as u32]));
    for t in tags {
        p.extend(t);
        p.extend(be32([at, steps.len() as u32]));
    }
    p.extend(steps);
    p
}

/// The pixel in the middle of a page painted with a colour of `profile`.
fn paint(profile: &[u8]) -> Result<[u8; 3], mupdf::Error> {
    let content = b"/C cs 0.2 0.4 0.6 scn 0 0 20 20 re f";
    let stream = |dict: &str, data: &[u8]| [format!("<<{dict}/Length {}>>stream\n", data.len()).as_bytes(), data, b"\nendstream"].concat();
    let objects = [
        b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
        b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
        b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 20 20]/Contents 4 0 R/Resources<</ColorSpace<</C[/ICCBased 5 0 R]>>>>>>".to_vec(),
        stream("", content),
        stream("/N 3", profile),
    ];
    let mut pdf = b"%PDF-2.0\n".to_vec();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, o) in objects.iter().enumerate() {
        xref += &format!("{:010} 00000 n \n", pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(o);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let start = pdf.len();
    pdf.extend_from_slice(xref.as_bytes());
    pdf.extend_from_slice(format!("trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n", objects.len() + 1).as_bytes());

    let page = Document::from_bytes(&pdf, "application/pdf")?.load_page(0)?;
    let pixmap = page.to_pixmap(&Matrix::IDENTITY, &Colorspace::device_rgb(), false, true)?;
    let at = 10 * pixmap.stride() as usize + 10 * 3;
    Ok(pixmap.samples()[at..at + 3].try_into().unwrap())
}

/// The profile of the test below is a sound one but for its dimensions: with real ones the
/// table decides the colour. (Without this the other test could pass without reaching it.)
#[test]
fn a_table_of_five_dimensions_is_used() {
    let [r, g, b] = paint(&profile([2; 5], 32, [0.4361, 0.2225, 0.0139])).unwrap();
    assert!(r > 250 && g < 5 && b < 5, "the red of sRGB, not {r} {g} {b}");
}

/// 61 * 7 * 161 * 245 * 255 points are 2^32 + 1529: the file holds 1529 of them, and lcms2mt
/// made room for as many, then looked up the colour gigabytes past the end.
/// Without the fix this does not fail but takes the whole test program down.
#[test]
fn a_table_whose_size_overflows_is_refused() {
    let colour = paint(&profile([61, 7, 161, 245, 255], 1529, [0.4361, 0.2225, 0.0139])).unwrap();
    assert_eq!(colour, [51, 102, 153], "painted as plain RGB, without the profile");
}
