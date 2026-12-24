//! PNG encoding.

use std::collections::HashMap;

use gulfo::{Error, Result};

/// Row-major RGBA pixels (not premultiplied).
pub type Pixels = Vec<[u8; 4]>;

fn failed(e: impl std::fmt::Display) -> Error {
    std::io::Error::other(format!("PNG: {e}")).into()
}

/// Encode an image as PNG: with a palette when it has at most 256 colors, as maps with
/// classes and categories do, else as RGBA.
pub fn png(pixels: &[[u8; 4]], width: usize, height: usize) -> Result<Vec<u8>> {
    assert_eq!(pixels.len(), width * height);
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, width as u32, height as u32);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let data = match palette(pixels) {
        Some((colors, index)) => {
            enc.set_color(png::ColorType::Indexed);
            enc.set_palette(colors.iter().flat_map(|c| [c[0], c[1], c[2]]).collect::<Vec<u8>>());
            enc.set_trns(colors.iter().map(|c| c[3]).collect::<Vec<u8>>());
            index
        }
        None => {
            enc.set_color(png::ColorType::Rgba);
            pixels.as_flattened().to_vec()
        }
    };
    let mut w = enc.write_header().map_err(failed)?;
    w.write_image_data(&data).map_err(failed)?;
    w.finish().map_err(failed)?;
    Ok(out)
}

fn palette(pixels: &[[u8; 4]]) -> Option<(Vec<[u8; 4]>, Vec<u8>)> {
    let mut colors: Vec<[u8; 4]> = Vec::new();
    let mut at: HashMap<[u8; 4], u8> = HashMap::new();
    let mut index = Vec::with_capacity(pixels.len());
    let mut last: Option<([u8; 4], u8)> = None;
    for &p in pixels {
        // transparent is one color, whatever it hides
        let p = if p[3] == 0 { [0; 4] } else { p };
        let i = match last {
            Some((c, i)) if c == p => i,
            _ => match at.get(&p) {
                Some(&i) => i,
                None => {
                    let i = u8::try_from(colors.len()).ok()?;
                    colors.push(p);
                    at.insert(p, i);
                    i
                }
            },
        };
        last = Some((p, i));
        index.push(i);
    }
    Some((colors, index))
}

/// Decode a PNG this module wrote: its pixels, width and height.
pub fn decode(b: &[u8]) -> Result<(Pixels, usize, usize)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(b));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut r = d.read_info().map_err(failed)?;
    let mut buf = vec![0; r.output_buffer_size().ok_or_else(|| failed("too large"))?];
    let i = r.next_frame(&mut buf).map_err(failed)?;
    if i.color_type != png::ColorType::Rgba {
        return Err(failed(format!("unexpected color type {:?}", i.color_type)));
    }
    let (px, _) = buf[..i.buffer_size()].as_chunks::<4>();
    Ok((px.to_vec(), i.width as usize, i.height as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let few: Pixels = (0..12).map(|i| if i % 3 == 0 { [0; 4] } else { [i, 2, 3, 128 + i] }).collect();
        let b = png(&few, 4, 3).unwrap();
        assert_eq!(b[25], 3, "a palette");
        assert_eq!(decode(&b).unwrap(), (few, 4, 3));
        let many: Pixels = (0..1000u32).map(|i| [(i % 251) as u8, (i / 251) as u8, 7, 255]).collect();
        let b = png(&many, 100, 10).unwrap();
        assert_eq!(b[25], 6, "RGBA");
        assert_eq!(decode(&b).unwrap(), (many, 100, 10));
    }
}
