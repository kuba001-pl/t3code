//! `surface-grain`: the web's faint noise over the sidebar. It is the same drawing, made once per
//! display scale away from the interface and then painted as still tiles.

use std::sync::Arc;

use gpui_kit::{
    App, Bounds, DevicePixels, Global, Hsla, IntoElement, RenderImage, Styled, SvgSize, Window,
    canvas, hsla, point, px, size,
};

/// `--surface-grain` and the side of its tile.
const SVG: &str = "<svg viewBox='0 0 256 256' xmlns='http://www.w3.org/2000/svg'><filter id='n'>\
<feTurbulence type='fractalNoise' baseFrequency='0.9' numOctaves='4' stitchTiles='stitch'/>\
</filter><rect width='100%' height='100%' filter='url(#n)' opacity='0.035'/></svg>";
const SIDE: f32 = 256.;

/// The tile for one display scale: `None` while it is drawn.
struct Tile {
    scale: f32,
    image: Option<Arc<RenderImage>>,
}

impl Global for Tile {}

fn tile(window: &Window, cx: &mut App) -> Option<Arc<RenderImage>> {
    let scale = window.scale_factor();
    if let Some(tile) = cx.try_global::<Tile>()
        && tile.scale == scale
    {
        return tile.image.clone();
    }
    cx.set_global(Tile { scale, image: None });
    let renderer = cx.svg_renderer();
    let side = DevicePixels((SIDE * scale).round() as i32);
    let drawn = cx.background_executor().spawn(async move {
        let svg = renderer.parse_svg(SVG.as_bytes()).ok()?;
        renderer
            .render_parsed(&svg, SvgSize::ExactSize(size(side, side)))
            .ok()
    });
    cx.spawn(async move |cx| {
        let image = drawn.await;
        cx.update(|cx| {
            cx.set_global(Tile { scale, image });
            cx.refresh_windows();
        });
    })
    .detach();
    None
}

/// `color` as it looks on average under the grain.
pub fn over(color: Hsla) -> Hsla {
    color.blend(hsla(0., 0., 0.75, 0.018))
}

/// The grain over the whole of its (relative) parent; it goes before the parent's other children.
pub fn grain() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |bounds, (), window, cx| {
            let Some(image) = tile(window, cx) else {
                return;
            };
            let side = px(SIDE);
            let mut y = bounds.top();
            while y < bounds.bottom() {
                let mut x = bounds.left();
                while x < bounds.right() {
                    let at = Bounds::new(point(x, y), size(side, side));
                    // A tile that cannot be painted leaves the plain colour.
                    let _ =
                        window.paint_image(bounds, at, Default::default(), image.clone(), 0, false);
                    x += side;
                }
                y += side;
            }
        },
    )
    .absolute()
    .inset_0()
}
