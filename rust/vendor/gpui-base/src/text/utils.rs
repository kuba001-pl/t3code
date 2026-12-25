use std::sync::Arc;

use data_url::DataUrl;
use gpui::{Image, ImageFormat};

/// Returns an ordered-list item's ordinal, defaulting omitted starts to one.
pub(super) fn ordered_list_ordinal(start: Option<u32>, ix: usize) -> u32 {
    start
        .unwrap_or(1)
        .saturating_add(u32::try_from(ix).unwrap_or(u32::MAX))
}

/// The marker of an ordered list's item: numbers, then letters, then Roman numerals in the lists
/// inside it, as `list-style-type` sets them. `depth` counts the ordered lists around it.
pub(super) fn list_item_prefix(ix: usize, start: Option<u32>, depth: usize) -> String {
    let ordinal = ordered_list_ordinal(start, ix);
    let label = match depth {
        2 if ordinal > 0 => letters(ordinal),
        3.. if (1..4000).contains(&ordinal) => roman(ordinal),
        _ => ordinal.to_string(),
    };
    format!("{label}.")
}

fn letters(mut remaining: u32) -> String {
    let mut letters = Vec::new();
    while remaining > 0 {
        remaining -= 1;
        letters.push((b'a' + (remaining % 26) as u8) as char);
        remaining /= 26;
    }
    letters.into_iter().rev().collect()
}

fn roman(mut remaining: u32) -> String {
    const STEPS: [(u32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut text = String::new();
    for (value, digits) in STEPS {
        while remaining >= value {
            remaining -= value;
            text.push_str(digits);
        }
    }
    text
}

/// Decodes a `data:` URL whose mime type names an image format GPUI can
/// decode. Anything else (another scheme, a non-image body, malformed
/// base64) yields `None`, and the caller keeps the URL URI-backed so GPUI's
/// own loader reports the failure.
pub(super) fn data_url_image(url: &str) -> Option<Arc<Image>> {
    let data_url = DataUrl::process(url).ok()?;
    let mime = data_url.mime_type();
    let format = ImageFormat::from_mime_type(&format!("{}/{}", mime.type_, mime.subtype))?;
    let (bytes, _fragment) = data_url.decode_to_vec().ok()?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

#[cfg(test)]
mod tests {
    use gpui::ImageFormat;

    use crate::text::utils::{data_url_image, list_item_prefix};

    #[test]
    fn test_data_url_image() {
        fn image(url: &str) -> (ImageFormat, Vec<u8>) {
            let image = data_url_image(url)
                .unwrap_or_else(|| panic!("expected an embedded image for {url:?}"));
            (image.format(), image.bytes().to_vec())
        }

        assert_eq!(
            image("data:image/png;base64,iVBORw0KGgo="),
            (ImageFormat::Png, b"\x89PNG\r\n\x1a\n".to_vec())
        );
        // Legacy mime aliases and the percent-encoded (non-base64) body form.
        assert_eq!(
            image("data:image/jpg;base64,/9j/4A=="),
            (ImageFormat::Jpeg, b"\xff\xd8\xff\xe0".to_vec())
        );
        assert_eq!(
            image("data:image/svg+xml,%3Csvg%3E%3C/svg%3E"),
            (ImageFormat::Svg, b"<svg></svg>".to_vec())
        );

        assert!(data_url_image("https://example.com/logo.png").is_none());
        assert!(data_url_image("data:text/plain;base64,aGVsbG8=").is_none());
        assert!(data_url_image("data:image/png;base64,not*base64").is_none());
        assert!(data_url_image("data:image/png").is_none());
    }

    #[test]
    fn list_markers_follow_the_browsers_styles() {
        for (ix, start, depth, expected) in [
            (0, None, 1, "1."),
            (9, Some(3), 1, "12."),
            (0, Some(1), 2, "a."),
            (1, Some(26), 2, "aa."),
            (0, Some(0), 2, "0."),
            (3, Some(1), 3, "iv."),
            (0, Some(1994), 4, "mcmxciv."),
            (0, Some(4000), 3, "4000."),
        ] {
            assert_eq!(list_item_prefix(ix, start, depth), expected);
        }
    }
}
