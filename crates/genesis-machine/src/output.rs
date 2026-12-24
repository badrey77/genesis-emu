//! PNG and WAV writers (no external dependencies).

// ── Minimal PNG encoder (no external deps) ─────────────────────────────────────

pub fn png_crc32(data: &[u8]) -> u32 {
    static mut TABLE: [u32; 256] = [0u32; 256];
    static INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INIT.get_or_init(|| unsafe {
        for n in 0usize..256 {
            let mut c = n as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 }; }
            TABLE[n] = c;
        }
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data { unsafe { crc = TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8); } }
    crc ^ 0xFFFF_FFFF
}

pub fn png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(tag);
    crc_buf.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(&crc_buf).to_be_bytes());
}

pub fn encode_png(fb: &[u8], w: u32, h: u32) -> Vec<u8> {
    // Build filtered rows (filter=0, RGB triples)
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for row in 0..h as usize {
        raw.push(0u8);
        for col in 0..w as usize {
            let i = (row * w as usize + col) * 4;
            raw.push(fb[i]);     // R
            raw.push(fb[i + 1]); // G
            raw.push(fb[i + 2]); // B
        }
    }

    let adler = {
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in &raw { s1 = (s1 + b as u32) % 65521; s2 = (s2 + s1) % 65521; }
        (s2 << 16) | s1
    };
    let mut zlib = Vec::new();
    zlib.extend_from_slice(&[0x78, 0x01]);
    let chunk_max = 65535usize;
    let mut pos = 0usize;
    while pos < raw.len() {
        let end = (pos + chunk_max).min(raw.len());
        let is_last = end == raw.len();
        let len = (end - pos) as u16;
        zlib.push(if is_last { 0x01 } else { 0x00 });
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
    }
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8bpc RGB
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);
    png
}

pub fn save_png_from_rgba_fb(path: &str, fb: &[u8], w: u32, h: u32) {
    if let Err(e) = std::fs::write(path, encode_png(fb, w, h)) {
        eprintln!("PNG save failed: {e}");
    } else {
        println!("PNG saved to {path}");
    }
}

pub fn save_wav(path: &str, samples: &[i16], rate: u32) -> std::io::Result<()> {
    let data_len = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples { out.extend_from_slice(&s.to_le_bytes()); }
    std::fs::write(path, out)
}
