//! Renders a phone to a PNG with a test pattern on its screen:
//! `cargo run -p t3-device3d --example render -- <out.png> <ios|android> <name> [yaw-deg] [w h]`.

use std::sync::Arc;

use t3_device3d::viewer::{Orientation, Screen, Viewer, now};
use t3_device3d::{glb, phone, resolve_model};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "/tmp/phone.png".into());
    let platform = args.get(2).cloned().unwrap_or_else(|| "android".into());
    let name = args.get(3).cloned().unwrap_or_else(|| "t3-pixel".into());
    let yaw: f32 = args.get(4).and_then(|a| a.parse().ok()).unwrap_or(0.);
    let w: f32 = args.get(5).and_then(|a| a.parse().ok()).unwrap_or(400.);
    let h: f32 = args.get(6).and_then(|a| a.parse().ok()).unwrap_or(700.);
    let (fw, fh) = if platform == "ios" {
        (1206u32, 2622u32)
    } else {
        (1080, 2400)
    };
    let model = resolve_model(&platform, &name)
        .map(|id| Arc::new(glb::load(t3_device3d::model_bytes(id)).expect("model")));
    let profile = phone::resolve(&platform, &name, fw as f32 / fh as f32);
    let mut viewer = Viewer::new(profile, model);
    viewer.resize(w, h, 1.);
    viewer.set_screen(
        Some(Screen {
            width: fw,
            height: fh,
            orientation: Orientation::Portrait,
        }),
        (fw, fh),
        profile,
        now(),
    );
    if yaw != 0. {
        let t = now();
        viewer.set_interaction(true, true, t);
        viewer.orbit(yaw.to_radians() / 0.006 / w, 0., t + 1.);
        viewer.set_interaction(false, true, t + 2.);
        let mut s = t + 2.;
        while viewer.advance(s) && s < t + 20_000. {
            s += 16.;
        }
    }
    let job = viewer
        .job(2, [0.04, 0.04, 0.04], [0.98, 0.98, 0.98])
        .expect("job");
    let started = std::time::Instant::now();
    let rendered = t3_device3d::render::render(&job);
    let render_ms = started.elapsed().as_secs_f64() * 1000.;
    // A gradient with stripes as the frame.
    let mut frame = vec![0u8; (fw * fh * 4) as usize];
    for y in 0..fh {
        for x in 0..fw {
            let o = ((y * fw + x) * 4) as usize;
            let stripe = ((x / 60 + y / 60) % 2) as u8 * 40;
            frame[o] = (200 - (y * 150 / fh) as u8).saturating_add(stripe);
            frame[o + 1] = (x * 200 / fw) as u8;
            frame[o + 2] = 60 + stripe;
            frame[o + 3] = 255;
        }
    }
    let started = std::time::Instant::now();
    let bgra = t3_device3d::render::compose(&rendered, Some((&frame, fw, fh)));
    let compose_ms = started.elapsed().as_secs_f64() * 1000.;
    let mut rgba = bgra;
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    image::save_buffer(
        &out,
        &rgba,
        rendered.width,
        rendered.height,
        image::ExtendedColorType::Rgba8,
    )
    .expect("save");
    println!("render {render_ms:.1}ms compose {compose_ms:.1}ms -> {out}");
}
