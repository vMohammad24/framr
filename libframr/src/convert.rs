use crate::output::PixelFormat;
use anyhow::{Result, anyhow};
use image::{ColorType, RgbaImage};

use crate::Frame;
use crate::transform::apply_transform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapturePixelOrder {
	Rgba,
	Bgra,
}

pub fn convert_to_rgba(data: &mut [u8], format: PixelFormat) -> Option<ColorType> {
	match format {
		PixelFormat::Xrgb8888 => {
			for chunk in data.chunks_exact_mut(4) {
				chunk.swap(0, 2);
				chunk[3] = 255;
			}
			Some(ColorType::Rgba8)
		}
		PixelFormat::Argb8888 => {
			for chunk in data.chunks_exact_mut(4) {
				chunk.swap(0, 2);
			}
			Some(ColorType::Rgba8)
		}
		PixelFormat::Xbgr8888 => {
			for chunk in data.chunks_exact_mut(4) {
				chunk[3] = 255;
			}
			Some(ColorType::Rgba8)
		}
		PixelFormat::Abgr8888 => Some(ColorType::Rgba8),
		PixelFormat::Xbgr2101010 => {
			for chunk in data.chunks_exact_mut(4) {
				let pixel = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);

				chunk[0] = ((pixel & 0x3FF) >> 2) as u8;
				chunk[1] = (((pixel >> 10) & 0x3FF) >> 2) as u8;
				chunk[2] = (((pixel >> 20) & 0x3FF) >> 2) as u8;
				chunk[3] = 255;
			}
			Some(ColorType::Rgba8)
		}
		PixelFormat::Abgr2101010 => {
			for chunk in data.chunks_exact_mut(4) {
				let pixel = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);

				chunk[0] = ((pixel & 0x3FF) >> 2) as u8;
				chunk[1] = (((pixel >> 10) & 0x3FF) >> 2) as u8;
				chunk[2] = (((pixel >> 20) & 0x3FF) >> 2) as u8;

				let a = (pixel >> 30) & 0x3;
				chunk[3] = (a * 85) as u8;
			}
			Some(ColorType::Rgba8)
		}
	}
}
pub fn convert_to_bgra(data: &mut [u8], format: PixelFormat) -> bool {
	match format {
		PixelFormat::Xrgb8888 | PixelFormat::Argb8888 => true,
		PixelFormat::Xbgr8888 => {
			for chunk in data.chunks_exact_mut(4) {
				chunk.swap(0, 2);
				chunk[3] = 255;
			}
			true
		}
		PixelFormat::Abgr8888 => {
			for chunk in data.chunks_exact_mut(4) {
				chunk.swap(0, 2);
			}
			true
		}
		PixelFormat::Xbgr2101010 => {
			for chunk in data.chunks_exact_mut(4) {
				let pixel = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);

				chunk[2] = ((pixel & 0x3FF) >> 2) as u8;
				chunk[1] = (((pixel >> 10) & 0x3FF) >> 2) as u8;
				chunk[0] = (((pixel >> 20) & 0x3FF) >> 2) as u8;
				chunk[3] = 255;
			}
			true
		}
		PixelFormat::Abgr2101010 => {
			for chunk in data.chunks_exact_mut(4) {
				let pixel = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);

				chunk[2] = ((pixel & 0x3FF) >> 2) as u8;
				chunk[1] = (((pixel >> 10) & 0x3FF) >> 2) as u8;
				chunk[0] = (((pixel >> 20) & 0x3FF) >> 2) as u8;

				let a = (pixel >> 30) & 0x3;
				chunk[3] = (a * 85) as u8;
			}
			true
		}
	}
}

pub(crate) fn frame_image(frame: Frame, order: CapturePixelOrder) -> Result<RgbaImage> {
	let height = usize::try_from(frame.format.height)?;
	let width = usize::try_from(frame.format.width)?;
	let stride = usize::try_from(frame.format.stride)?;
	let row_size = width * 4;
	let mut raw = {
		let bytes = frame.bytes()?;
		let bytes = bytes.as_ref();
		if stride < row_size || bytes.len() < stride * height {
			return Err(anyhow!("invalid screenshot buffer layout"));
		}
		if stride == row_size {
			bytes[..row_size * height].to_vec()
		} else {
			let mut packed = Vec::with_capacity(row_size * height);
			for row in bytes.chunks_exact(stride).take(height) {
				packed.extend_from_slice(&row[..row_size]);
			}
			packed
		}
	};
	let format = frame.format.format;
	let transform = frame.transform;
	drop(frame);
	match order {
		CapturePixelOrder::Rgba => {
			convert_to_rgba(&mut raw, format);
		}
		CapturePixelOrder::Bgra => {
			convert_to_bgra(&mut raw, format);
		}
	}
	let image = RgbaImage::from_raw(width as u32, height as u32, raw)
		.ok_or_else(|| anyhow!("failed to create image buffer"))?;
	Ok(apply_transform(image, transform))
}
