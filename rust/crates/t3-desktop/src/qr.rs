//! Draws a link's QR code (`QRCodeSvg`); the encoder is `t3_protocol::qr`.

use gpui_kit::{Hsla, IntoElement, Styled, px};

pub use t3_client::t3_protocol::qr::{Ecc, QrCode, encode_text};

/// `QRCodeSvg`: the code at `size` px with `margin` light modules, dark runs in `color` (the
/// light modules are the caller's background).
pub fn element(code: QrCode, size: f32, margin: usize, color: Hsla) -> impl IntoElement {
    gpui_kit::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let cell = size / (code.size + margin * 2) as f32;
            for y in 0..code.size {
                let mut start = None;
                for x in 0..=code.size {
                    match (code.module(x, y), start) {
                        (true, None) => start = Some(x),
                        (false, Some(from)) => {
                            window.paint_quad(gpui_kit::fill(
                                gpui_kit::Bounds {
                                    origin: gpui_kit::point(
                                        bounds.origin.x + px((from + margin) as f32 * cell),
                                        bounds.origin.y + px((y + margin) as f32 * cell),
                                    ),
                                    size: gpui_kit::size(px((x - from) as f32 * cell), px(cell)),
                                },
                                color,
                            ));
                            start = None;
                        }
                        _ => {}
                    }
                }
            }
        },
    )
    .size(px(size))
}
