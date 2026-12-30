use super::*;

fn two_region_rgb(width: u16, height: u16) -> Vec<u8> {
    let mut rgb = vec![0u8; usize::from(width) * usize::from(height) * 3];
    for y in 0..usize::from(height) {
        for x in 0..usize::from(width) {
            let off = (y * usize::from(width) + x) * 3;
            if y < usize::from(height) / 2 {
                // Top half: bright red visible page content.
                rgb[off] = 230;
                rgb[off + 1] = 30;
                rgb[off + 2] = 30;
            } else {
                // Bottom half: bright white where the sensitive box sits.
                rgb[off] = 250;
                rgb[off + 1] = 250;
                rgb[off + 2] = 250;
            }
        }
    }
    rgb
}

#[test]
fn blanks_target_box_while_keeping_rest_of_frame_visible() {
    let rgb = two_region_rgb(64, 64);
    let jpeg = encode_baseline_rgb_jpeg(64, 64, &rgb).unwrap();

    let secret_box = ViewportBox {
        x: 16.0,
        y: 40.0,
        width: 32.0,
        height: 16.0,
        viewport_width: 64.0,
        viewport_height: 64.0,
    };
    let blanked = blank_jpeg_boxes(&jpeg, &[secret_box]).unwrap();
    let decoded = decode_jpeg_rgb(&blanked).unwrap();
    assert_eq!((decoded.width, decoded.height), (64, 64));

    // Inside the secret box: dark charcoal (~28, 28, 28), not white (~250).
    for y in 40..56 {
        for x in 16..48 {
            let [r, g, b] = decoded.pixel(x, y).unwrap();
            assert!(
                r < 50 && g < 50 && b < 50,
                "pixel ({x},{y}) inside blanked box leaked: ({r},{g},{b})"
            );
        }
    }

    // Top half (outside box): still bright red.
    let [r, g, b] = decoded.pixel(32, 8).unwrap();
    assert!(
        r > 200 && g < 60 && b < 60,
        "pixel outside blanked box was corrupted: ({r},{g},{b})"
    );
}

#[test]
fn scales_css_box_into_downscaled_screencast_frame() {
    // Screencast frame is 64x32 while CSS viewport is 128x64 (0.5x scale).
    let rgb = two_region_rgb(64, 32);
    let jpeg = encode_baseline_rgb_jpeg(64, 32, &rgb).unwrap();
    let css_box = ViewportBox {
        x: 32.0,
        y: 36.0,
        width: 64.0,
        height: 20.0,
        viewport_width: 128.0,
        viewport_height: 64.0,
    };
    let blanked = blank_jpeg_boxes(&jpeg, &[css_box]).unwrap();
    let decoded = decode_jpeg_rgb(&blanked).unwrap();
    let [r, g, b] = decoded.pixel(32, 24).unwrap();
    assert!(
        r < 50 && g < 50 && b < 50,
        "scaled box not blanked: ({r},{g},{b})"
    );
    let [tr, tg, tb] = decoded.pixel(32, 4).unwrap();
    assert!(
        tr > 200 && tg < 60 && tb < 60,
        "top region damaged: ({tr},{tg},{tb})"
    );
}

#[test]
fn empty_boxes_and_stub_jpeg_borrow_without_reencoding() {
    let stub = [0xFF, 0xD8, 0xFF, 0xD9];
    let b = ViewportBox {
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        viewport_width: 100.0,
        viewport_height: 100.0,
    };
    assert!(matches!(
        blank_jpeg_boxes(&stub, &[b]).unwrap(),
        Cow::Borrowed(_)
    ));
    let raw = b"not-even-jpeg";
    assert!(matches!(
        blank_jpeg_boxes(raw, &[]).unwrap(),
        Cow::Borrowed(_)
    ));
}

#[test]
fn corrupt_or_non_baseline_jpeg_fails_closed_when_boxes_present() {
    let b = ViewportBox {
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        viewport_width: 100.0,
        viewport_height: 100.0,
    };
    assert!(blank_jpeg_boxes(b"not-a-jpeg", &[b]).is_err());
    // Progressive SOF2 marker must fail closed instead of passing unblanked bytes through.
    let progressive = [0xFF, 0xD8, 0xFF, 0xC2, 0x00, 0x04, 0x08, 0x00, 0xFF, 0xD9];
    assert!(blank_jpeg_boxes(&progressive, &[b]).is_err());
}
