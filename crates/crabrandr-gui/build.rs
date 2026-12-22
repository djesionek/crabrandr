//! Turns the 32 pixel PNG of the logo into the raw pixels of the window icon (`src/icon.rs`),
//! so the program needs no PNG decoder.

use std::{env, error::Error, fs, io::BufReader, path::Path};

const SOURCE: &str = "icons/32x32.png";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={SOURCE}");
    let file = fs::File::open(SOURCE).map_err(|e| format!("{SOURCE}: {e}"))?;
    let mut reader = png::Decoder::new(BufReader::new(file)).read_info()?;
    let mut pixels = vec![0; reader.output_buffer_size().ok_or("the icon is too large")?];
    let info = reader.next_frame(&mut pixels)?;
    let format = (info.color_type, info.bit_depth, info.width, info.height);
    if format != (png::ColorType::Rgba, png::BitDepth::Eight, 32, 32) {
        return Err(format!("{SOURCE} is not 32 x 32 in 8 bit RGBA but {format:?}").into());
    }
    let out = env::var("OUT_DIR")?;
    fs::write(Path::new(&out).join("window-icon.rgba"), &pixels)?;
    Ok(())
}
