use std::io::Read;

use flate2::{Decompress, FlushDecompress, Status};
use zune_jpeg::{
    JpegDecoder,
    zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
};

use crate::{
    error::{Error, ErrorKind, Result},
    framebuffer::Framebuffer,
    geometry::{Extent, Rect},
};

use super::{MAX_COMPRESSED, bounded_bytes, byte, pixel, u16_be, u32_be};

fn proto(msg: impl Into<String>) -> Error {
    Error::with_detail(ErrorKind::Protocol, msg)
}

pub(super) struct CompressionDecoder {
    zlib: Decompress,
    tight: [Decompress; 4],
}

impl CompressionDecoder {
    pub fn new() -> Self {
        Self {
            zlib: Decompress::new(true),
            tight: std::array::from_fn(|_| Decompress::new(true)),
        }
    }

    pub fn decode(
        &mut self,
        reader: &mut impl Read,
        rect: Rect,
        frame: &mut Framebuffer,
        encoding: i32,
    ) -> Result<()> {
        rect.validate(frame.size)?;
        match encoding {
            2 | 4 => rre(reader, rect, frame, encoding == 4),
            6 => {
                let length = u32_be(reader)? as usize;
                let compressed = bounded_bytes(reader, length, MAX_COMPRESSED)?;
                let data = inflate(
                    &mut self.zlib,
                    &compressed,
                    rect.width as usize * rect.height as usize * 4,
                )?;
                frame.raw_bgra(rect, &data)
            }
            7 => self.tight(reader, rect, frame),
            _ => Err(proto("Unsupported compression decoder")),
        }
    }

    fn tight(&mut self, reader: &mut impl Read, rect: Rect, frame: &mut Framebuffer) -> Result<()> {
        if rect.width > 2048 {
            return Err(proto("Tight rectangle exceeds 2048 px width"));
        }
        let control = byte(reader)?;
        for (index, stream) in self.tight.iter_mut().enumerate() {
            if control & (1 << index) != 0 {
                stream.reset(true);
            }
        }
        let mode = control >> 4;
        if mode == 8 {
            return frame.fill(rect, tight_pixel(reader)?);
        }
        if mode == 9 {
            let length = compact_length(reader)?;
            let data = bounded_bytes(reader, length, 4_194_303)?;
            let options = DecoderOptions::default()
                .jpeg_set_out_colorspace(ColorSpace::RGBA)
                .set_max_width(rect.width as usize)
                .set_max_height(rect.height as usize);
            let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
            decoder
                .decode_headers()
                .map_err(|e| proto(format!("Invalid Tight JPEG: {e}")))?;
            if decoder.dimensions() != Some((rect.width as usize, rect.height as usize)) {
                return Err(proto("JPEG dimensions mismatch"));
            }
            let rgba = decoder
                .decode()
                .map_err(|e| proto(format!("Invalid Tight JPEG: {e}")))?;
            return frame.write_rgba(rect, &rgba);
        }
        if mode > 7 {
            return Err(proto("Unrequested Tight compression mode"));
        }
        let filter = if mode & 4 != 0 { byte(reader)? } else { 0 };
        let palette = if filter == 1 {
            let count = usize::from(byte(reader)?) + 1;
            if count < 2 {
                return Err(proto("Tight palette too small"));
            }
            let mut palette = Vec::with_capacity(count);
            for _ in 0..count {
                palette.push(tight_pixel(reader)?);
            }
            palette
        } else {
            Vec::new()
        };
        let pixels = rect.width as usize * rect.height as usize;
        let length = match filter {
            0 | 2 => pixels * 3,
            1 if palette.len() == 2 => rect.width.div_ceil(8) as usize * rect.height as usize,
            1 => pixels,
            _ => return Err(proto("Unsupported Tight filter")),
        };
        let data = if length < 12 {
            bounded_bytes(reader, length, 12)?
        } else {
            let compressed_length = compact_length(reader)?;
            let compressed = bounded_bytes(reader, compressed_length, 4_194_303)?;
            inflate(&mut self.tight[usize::from(mode & 3)], &compressed, length)?
        };
        let mut rgba = vec![0; pixels * 4];
        match filter {
            0 => {
                for (input, output) in data
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(rgba.as_chunks_mut::<4>().0)
                {
                    output.copy_from_slice(&[input[0], input[1], input[2], 255]);
                }
            }
            1 => {
                for y in 0..rect.height as usize {
                    for x in 0..rect.width as usize {
                        let index = if palette.len() == 2 {
                            usize::from(
                                (data[y * rect.width.div_ceil(8) as usize + x / 8] >> (7 - x % 8))
                                    & 1,
                            )
                        } else {
                            usize::from(data[y * rect.width as usize + x])
                        };
                        let color = palette
                            .get(index)
                            .ok_or_else(|| proto("Invalid Tight palette index"))?;
                        let start = (y * rect.width as usize + x) * 4;
                        rgba[start..start + 4].copy_from_slice(color);
                    }
                }
            }
            2 => {
                let width = rect.width as usize;
                for y in 0..rect.height as usize {
                    for x in 0..width {
                        for component in 0..3 {
                            let offset = (y * width + x) * 4 + component;
                            let left = if x > 0 { i32::from(rgba[offset - 4]) } else { 0 };
                            let above = if y > 0 {
                                i32::from(rgba[offset - width * 4])
                            } else {
                                0
                            };
                            let corner = if x > 0 && y > 0 {
                                i32::from(rgba[offset - width * 4 - 4])
                            } else {
                                0
                            };
                            rgba[offset] = ((left + above - corner).clamp(0, 255) as u8)
                                .wrapping_add(data[(y * width + x) * 3 + component]);
                        }
                        rgba[(y * width + x) * 4 + 3] = 255;
                    }
                }
            }
            _ => unreachable!(),
        }
        frame.write_rgba(rect, &rgba)
    }
}

fn tight_pixel(reader: &mut impl Read) -> Result<[u8; 4]> {
    let mut color = [0; 3];
    reader.read_exact(&mut color)?;
    Ok([color[0], color[1], color[2], 255])
}

fn compact_length(reader: &mut impl Read) -> Result<usize> {
    let first = byte(reader)?;
    let mut length = usize::from(first & 127);
    if first & 128 != 0 {
        let second = byte(reader)?;
        length |= usize::from(second & 127) << 7;
        if second & 128 != 0 {
            length |= usize::from(byte(reader)?) << 14;
        }
    }
    Ok(length)
}

fn inflate(stream: &mut Decompress, compressed: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut output = vec![0; expected + 1];
    let input_before = stream.total_in();
    let output_before = stream.total_out();
    let status = stream
        .decompress(compressed, &mut output, FlushDecompress::Sync)
        .map_err(|e| proto(format!("Invalid compressed rectangle: {e}")))?;
    if (stream.total_in() - input_before) as usize != compressed.len()
        || (stream.total_out() - output_before) as usize != expected
    {
        return Err(proto("Compressed rectangle length mismatch"));
    }
    if status == Status::StreamEnd {
        stream.reset(true);
    }
    output.truncate(expected);
    Ok(output)
}

fn rre(reader: &mut impl Read, rect: Rect, frame: &mut Framebuffer, compact: bool) -> Result<()> {
    let count = u32_be(reader)?;
    if count > 1_000_000 {
        return Err(proto("Too many RRE subrectangles"));
    }
    frame.fill(rect, pixel(reader, 4)?)?;
    let extent = Extent::new(rect.width, rect.height)?;
    for _ in 0..count {
        let color = pixel(reader, 4)?;
        let mut read_coord = || -> Result<u32> {
            if compact {
                Ok(u32::from(byte(reader)?))
            } else {
                Ok(u32::from(u16_be(reader)?))
            }
        };
        let sub = Rect {
            x: read_coord()?,
            y: read_coord()?,
            width: read_coord()?,
            height: read_coord()?,
        };
        sub.validate(extent)?;
        frame.fill(
            Rect {
                x: rect.x + sub.x,
                y: rect.y + sub.y,
                ..sub
            },
            color,
        )?;
    }
    Ok(())
}
