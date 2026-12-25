//! The brotli decoder bundled with MuPDF, reached through the `BrotliDecode` filter of a
//! PDF stream. Guards the backport of CVE-2026-111497 (see vendor/PATCHES.md): the fix is
//! in a fork of mupdf-sys, where an update of the fork could lose it unnoticed.

use mupdf::pdf::PdfDocument;
use std::sync::mpsc;
use std::time::Duration;

/// Decodes `data` as the content stream of a one-page PDF. Fails if MuPDF does not come back.
fn decode(data: &[u8]) -> Result<Vec<u8>, String> {
    let objects: [Vec<u8>; 4] = [
        b"<</Type/Catalog/Pages 2 0 R>>".to_vec(),
        b"<</Type/Pages/Kids[3 0 R]/Count 1>>".to_vec(),
        b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R>>".to_vec(),
        [format!("<</Filter/BrotliDecode/Length {}>>stream\n", data.len()).as_bytes(), data, b"\nendstream"].concat(),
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
    pdf.extend_from_slice(
        format!("trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n", objects.len() + 1).as_bytes(),
    );

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let read = || PdfDocument::from_bytes(&pdf)?.new_indirect(4, 0)?.read_stream();
        let _ = tx.send(read().map_err(|e: mupdf::Error| e.to_string()));
    });
    rx.recv_timeout(Duration::from_secs(30)).expect("the brotli decoder did not come back")
}

/// Writes the fields of a brotli stream, least significant bit first.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: usize,
}

impl Bits {
    fn put(&mut self, value: u32, count: usize) -> &mut Self {
        for i in 0..count {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> i & 1) as u8) << (self.used % 8);
            self.used += 1;
        }
        self
    }

    fn align(&mut self) -> &mut Self {
        self.used = self.bytes.len() * 8;
        self
    }
}

/// A stream whose only block of literals (2^24 of them) ends inside a command. A switch to
/// the next block is then invalid, because there is only one block type. Every symbol takes
/// 0 bits, so the stream is tiny.
fn block_switch_with_one_type() -> Vec<u8> {
    let mut b = Bits::default();
    b.put(0, 1); // 64 KB window
    // An uncompressed meta-block, so that the ring buffer is not flushed at the switch.
    b.put(0, 1).put(0, 2).put(30_000 - 1, 16).put(1, 1).align();
    for _ in 0..30_000 {
        b.put(b'B'.into(), 8);
    }
    b.put(1, 1).put(0, 1).put(2, 2).put(0xFF_FFFF, 24); // the last meta-block: 2^24 bytes
    b.put(0, 3); // one block type each for literals, commands and distances
    b.put(0, 2 + 4).put(0, 2).put(0, 2); // distance parameters, context mode, one tree each
    b.put(1, 2).put(0, 2).put(b'A'.into(), 8); // literals: only 'A'
    b.put(1, 2).put(0, 2).put(504, 10); // commands: only "insert 22594 + 24 extra bits, copy 2"
    b.put(1, 2).put(0, 2).put(0, 6); // distances: only "the last one"
    b.put((1 << 24) - 10_000 - 22_594, 24).put(0, 24); // the second command crosses the end
    b.align();
    // Input to spare sends the decoder down its fast path, which used to ignore the error.
    b.bytes.extend_from_slice(&[0; 256]);
    b.bytes
}

#[test]
fn decodes_a_valid_stream() {
    let compressed = b"\x1b\x1f\x01\xf8\x2d\x8f\xb7\x91\xf1\x2b\x46\x3a\x52\x71\x61\x2c\xdf\x97\x2f\x94\x94\x20\x0a\x42\x4d\xf5\x42\x23\x33\x51\x64\x8a\xda\x68\x29\x6c\x4d\xc1\xd0\x34\x15\x99\x99\x9a\x4c\x8b\x49\x89\x11\x63\x06\xb1\x8d\xd8\x92\x38\x44\x27\xb6\x00";
    let text = b"BT /F1 24 Tf 20 40 Td (Kikai) Tj ET\n".repeat(8);
    assert_eq!(decode(compressed).unwrap(), text);
}

#[test]
fn rejects_a_block_switch_with_one_block_type() {
    // MuPDF returns what it had decoded, or the error; either way it must come back.
    if let Ok(out) = decode(&block_switch_with_one_type()) {
        assert!(out.len() <= 30_000 + (1 << 24), "{} bytes", out.len());
    }
}
