//! The window icon of the editor and the chooser: the logo, from the small drawing at 32
//! pixels. The tray icon is not this one (`crate::tray`).

use iced::window;

const SIZE: u32 = 32;

/// The logo, for [`window::Settings::icon`].
pub fn window_icon() -> Option<window::Icon> {
    let pixels = include_bytes!(concat!(env!("OUT_DIR"), "/window-icon.rgba"));
    window::icon::from_rgba(pixels.to_vec(), SIZE, SIZE).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_is_the_logo_in_straight_rgba() {
        let (pixels, size) = window_icon().expect("an icon").into_raw();
        assert_eq!((size.width, size.height), (SIZE, SIZE));
        let at = |x: u32, y: u32| {
            let start = ((y * SIZE + x) * 4) as usize;
            &pixels[start..start + 4]
        };
        // The corner is empty, the body red, and a screen beside its pupil light blue.
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(16, 22), [0xe5, 0x48, 0x4d, 0xff]);
        assert_eq!(at(7, 7), [0xb9, 0xd0, 0xff, 0xff]);
    }
}
