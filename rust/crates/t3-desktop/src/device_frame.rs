//! The Device panel's 3D view, drawn as the phone's front (`phoneScene.ts` with the shapes of
//! `shapeProfile.ts`): a metal body, the glass face, the side buttons and the live screen with
//! the profile's corner radius. GPUI has no 3D renderer, so the model is shown straight on, the
//! pose `phoneViewer.ts` starts in and returns to on "Restore 3D view".

use gpui_kit::{Bounds, Corners, Hsla, Pixels, Window, point, px, rgb, size};

/// `SCREEN_HEIGHT` in `phoneScene.ts`: the model's units, the screen is this tall.
const SCREEN_HEIGHT: f32 = 2.2;
/// `deviceFraming.ts` fits the model at `0.565` of the camera's reach: 88.5% of the view.
const FILL: f32 = 1.0 / (2.0 * 0.565);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Edge {
    Left,
    Right,
    Top,
}

/// `DeviceShapeProfile`, the fields the front shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    bezel: f32,
    body_radius: f32,
    screen_radius: f32,
    buttons: &'static [(Edge, f32, f32)],
}

const IOS_PHONE: Shape = Shape {
    bezel: 0.055,
    body_radius: 0.15,
    screen_radius: 0.105,
    buttons: &[
        (Edge::Right, 0.35, 0.3),
        (Edge::Left, 0.48, 0.18),
        (Edge::Left, 0.22, 0.18),
    ],
};

const IOS_TABLET: Shape = Shape {
    bezel: 0.065,
    body_radius: 0.105,
    screen_radius: 0.045,
    buttons: &[
        (Edge::Top, 0.5, 0.15),
        (Edge::Right, 0.78, 0.13),
        (Edge::Right, 0.58, 0.13),
    ],
};

const ANDROID_PHONE: Shape = Shape {
    bezel: 0.035,
    body_radius: 0.115,
    screen_radius: 0.08,
    buttons: &[(Edge::Right, 0.2, 0.24), (Edge::Right, 0.65, 0.32)],
};

/// `resolveDeviceShape`: tablets by name, else by a wide portrait aspect.
pub fn shape(platform: &str, name: &str, portrait_aspect: f32) -> Shape {
    let lower = name.to_ascii_lowercase();
    let word = |w: &str| {
        lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == w)
    };
    let tablet = word("ipad")
        || word("tablet")
        || (!word("iphone") && !word("phone") && portrait_aspect >= 0.6);
    match (platform == "ios", tablet) {
        (true, true) | (false, true) => IOS_TABLET,
        (true, false) => IOS_PHONE,
        (false, false) => ANDROID_PHONE,
    }
}

/// Where everything goes for a screen of `aspect` (width / height) in `bounds`.
pub struct Layout {
    scale: f32,
    body: Bounds<Pixels>,
    pub screen: Bounds<Pixels>,
    pub screen_radius: Pixels,
    shape: Shape,
}

pub fn layout(bounds: Bounds<Pixels>, aspect: f32, shape: Shape) -> Option<Layout> {
    let screen_w = SCREEN_HEIGHT * aspect;
    let (body_w, body_h) = (
        screen_w + shape.bezel * 2.0,
        SCREEN_HEIGHT + shape.bezel * 2.0,
    );
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    if bw <= 0.0 || bh <= 0.0 || aspect <= 0.0 {
        return None;
    }
    let scale = FILL * (bw / body_w).min(bh / body_h);
    let center = point(
        f32::from(bounds.origin.x) + bw / 2.0,
        f32::from(bounds.origin.y) + bh / 2.0,
    );
    let rect = |w: f32, h: f32| {
        Bounds::new(
            point(
                px(center.x - w * scale / 2.0),
                px(center.y - h * scale / 2.0),
            ),
            size(px(w * scale), px(h * scale)),
        )
    };
    Some(Layout {
        scale,
        body: rect(body_w, body_h),
        screen: rect(screen_w, SCREEN_HEIGHT),
        screen_radius: px(shape.screen_radius * scale),
        shape,
    })
}

fn quad(window: &mut Window, bounds: Bounds<Pixels>, radius: Pixels, color: Hsla) {
    window.paint_quad(gpui_kit::fill(bounds, color).corner_radii(Corners::all(radius)));
}

/// Paints the body, buttons and glass; the caller paints the screen into `layout.screen`.
pub fn paint_body(window: &mut Window, layout: &Layout) {
    // `phoneScene.ts` materials: brushed metal 0xb5bcc7, glass 0x141820.
    let metal: Hsla = rgb(0xb5bcc7).into();
    let glass: Hsla = rgb(0x141820).into();
    let s = layout.scale;
    let body = layout.body;
    let (bx, by) = (f32::from(body.origin.x), f32::from(body.origin.y));
    let (w, h) = (f32::from(body.size.width), f32::from(body.size.height));
    for &(edge, offset, length) in layout.shape.buttons {
        // A 0.026-thick button centred 0.015 outside the body edge; its outer half shows.
        let thick = 0.026 * s;
        let along = length * s;
        let at = offset * s;
        let rect = match edge {
            Edge::Left => Bounds::new(
                point(
                    px(bx - 0.015 * s - thick / 2.0),
                    px(by + h / 2.0 - at - along / 2.0),
                ),
                size(px(thick), px(along)),
            ),
            Edge::Right => Bounds::new(
                point(
                    px(bx + w + 0.015 * s - thick / 2.0),
                    px(by + h / 2.0 - at - along / 2.0),
                ),
                size(px(thick), px(along)),
            ),
            Edge::Top => Bounds::new(
                point(
                    px(bx + w / 2.0 + at - along / 2.0),
                    px(by - 0.015 * s - thick / 2.0),
                ),
                size(px(along), px(thick)),
            ),
        };
        quad(window, rect, px(thick / 2.0), metal);
    }
    quad(window, body, px(layout.shape.body_radius * s), metal);
    let inset = 0.007 * s;
    let face = Bounds::new(
        point(px(bx + inset), px(by + inset)),
        size(px(w - inset * 2.0), px(h - inset * 2.0)),
    );
    quad(
        window,
        face,
        px((layout.shape.body_radius - 0.01) * s),
        glass,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_profile_like_resolve_device_shape() {
        assert_eq!(shape("ios", "iPad Pro 11-inch (M5)", 0.69), IOS_TABLET);
        assert_eq!(shape("ios", "iphone-18-pro", 0.46), IOS_PHONE);
        assert_eq!(shape("ios", "ipad-pro-11", 0.69), IOS_TABLET);
        assert_eq!(shape("android", "t3-pixel", 0.45), ANDROID_PHONE);
        assert_eq!(shape("android", "Pixel Tablet", 0.62), IOS_TABLET);
    }

    #[test]
    fn fits_the_body_at_the_framing_fill() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(400.), px(800.)));
        let layout = layout(bounds, 0.45, IOS_PHONE).unwrap();
        let body_h = f32::from(layout.body.size.height);
        assert!((body_h / 800.0 - FILL).abs() < 0.01, "{body_h}");
        let screen = layout.screen;
        assert!((f32::from(screen.size.width) / f32::from(screen.size.height) - 0.45).abs() < 1e-4);
    }
}
