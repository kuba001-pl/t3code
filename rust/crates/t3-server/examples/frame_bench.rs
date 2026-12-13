//! Temporary: times the old per-frame pipeline on a dumped ring frame.
use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).expect("frame.bin");
    let bytes = std::fs::read(path).unwrap();
    let w = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let h = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let stride = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let data = &bytes[12..];
    let n = 30;
    let t = Instant::now();
    let mut jpeg = Vec::new();
    for _ in 0..n {
        jpeg = t3_server::device::bench_scale_and_encode(w, h, stride, data);
    }
    let enc = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
    let t = Instant::now();
    for _ in 0..n {
        let mut rgba = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .into_rgba8();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        std::hint::black_box(rgba);
    }
    let dec = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
    println!(
        "{w}x{h}: scale+jpeg encode {enc:.2} ms, jpeg {} KB, decode+swap {dec:.2} ms",
        jpeg.len() / 1024
    );
}
