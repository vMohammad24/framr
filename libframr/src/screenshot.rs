use anyhow::{Result, anyhow};
use image::{
	RgbaImage,
	imageops::{FilterType, resize},
};

use crate::convert::{CapturePixelOrder, convert_to_rgba, frame_image};
use crate::output::bounding_region;
use crate::{Frame, FrameData, FrameFormat, OutputInfo, PixelFormat, Transform};

pub struct ScreenshotRows {
	width: u32,
	height: u32,
	layers: Vec<ScreenshotLayer>,
}

struct ScreenshotLayer {
	frame: Frame,
	x: u32,
	y: u32,
	width: u32,
	height: u32,
}

impl ScreenshotRows {
	pub(crate) fn single(frame: Frame) -> Self {
		let (width, height) = frame_size(&frame);
		Self {
			width,
			height,
			layers: vec![ScreenshotLayer {
				frame,
				x: 0,
				y: 0,
				width,
				height,
			}],
		}
	}

	pub(crate) fn desktop(frames: Vec<(OutputInfo, Frame)>) -> Result<Self> {
		let outputs: Vec<_> = frames.iter().map(|(output, _)| output.clone()).collect();
		let bounds = bounding_region(&outputs).ok_or(crate::error::FramrError::NoOutputs)?;
		let (mut sx, mut sy) = (1.0_f64, 1.0_f64);
		for (output, frame) in &frames {
			let (width, height) = frame_size(frame);
			sx = sx.max(f64::from(width) / f64::from(output.logical_size.width.max(1)));
			sy = sy.max(f64::from(height) / f64::from(output.logical_size.height.max(1)));
		}
		let mut layers = Vec::with_capacity(frames.len());
		for (output, frame) in frames {
			let x = i64::from(output.logical_position.x) - i64::from(bounds.position.x);
			let y = i64::from(output.logical_position.y) - i64::from(bounds.position.y);
			let left = (x as f64 * sx).round() as u32;
			let top = (y as f64 * sy).round() as u32;
			let right = ((x + i64::from(output.logical_size.width)) as f64 * sx).round() as u32;
			let bottom = ((y + i64::from(output.logical_size.height)) as f64 * sy).round() as u32;
			let width = (right - left).max(1);
			let height = (bottom - top).max(1);
			let frame = if frame_size(&frame) == (width, height) {
				frame
			} else {
				let timestamp = frame.timestamp;
				let image = frame_image(frame, CapturePixelOrder::Rgba)?;
				let image = resize(&image, width, height, FilterType::Triangle);
				Frame::from_owned(
					image.into_raw(),
					FrameFormat {
						format: PixelFormat::Abgr8888,
						width: width as i32,
						height: height as i32,
						stride: (width * 4) as i32,
					},
					Transform::Normal,
					timestamp,
				)
			};
			layers.push(ScreenshotLayer {
				frame,
				x: left,
				y: top,
				width,
				height,
			});
		}
		Ok(Self {
			width: ((f64::from(bounds.size.width) * sx).round() as u32).max(1),
			height: ((f64::from(bounds.size.height) * sy).round() as u32).max(1),
			layers,
		})
	}

	pub(crate) fn into_image(self) -> Result<RgbaImage> {
		let mut image = RgbaImage::new(self.width, self.height);
		for layer in self.layers {
			let output = frame_image(layer.frame, CapturePixelOrder::Rgba)?;
			image::imageops::replace(&mut image, &output, i64::from(layer.x), i64::from(layer.y));
		}
		Ok(image)
	}

	pub fn dimensions(&self) -> (u32, u32) {
		(self.width, self.height)
	}

	pub fn read_row(&self, y: u32, row: &mut [u8]) -> Result<()> {
		if y >= self.height || row.len() != self.width as usize * 4 {
			return Err(anyhow!("invalid screenshot row"));
		}
		row.fill(0);
		for layer in &self.layers {
			if !(layer.y..layer.y + layer.height).contains(&y) {
				continue;
			}
			let frame = &layer.frame;
			let width = frame.format.width as usize;
			let height = frame.format.height as usize;
			let stride = frame.format.stride as usize;
			let bytes = frame.bytes()?;
			let bytes = bytes.as_ref();
			if width * 4 > stride || stride * height > bytes.len() {
				return Err(anyhow!("invalid screenshot buffer layout"));
			}
			let y = y - layer.y;
			let width_to_copy = layer.width.min(self.width.saturating_sub(layer.x));
			if width_to_copy == 0 {
				continue;
			}
			let dest = &mut row[layer.x as usize * 4..(layer.x + width_to_copy) as usize * 4];
			if frame.transform == Transform::Normal {
				let start = y as usize * stride;
				let end = start + dest.len();
				dest.copy_from_slice(&bytes[start..end]);
			} else {
				for (x, pixel) in dest.as_chunks_mut::<4>().0.iter_mut().enumerate() {
					let (sx, sy) = frame.transform.source_pixel(
						x as u32,
						y,
						width as u32 - 1,
						height as u32 - 1,
					);
					let start = sy as usize * stride + sx as usize * 4;
					pixel.copy_from_slice(&bytes[start..start + 4]);
				}
			}
			convert_to_rgba(dest, frame.format.format);
		}
		Ok(())
	}

	pub fn release_resident_pages(&self) {
		self.release_pages(true);
	}

	pub fn release_progress_pages(&self) {
		self.release_pages(false);
	}

	fn release_pages(&self, include_rotated: bool) {
		for layer in &self.layers {
			if (include_rotated || !layer.frame.transform.swaps_axes())
				&& let FrameData::SharedMemory(mapping) = &layer.frame.data
			{
				unsafe {
					let _ = mapping.unchecked_advise(memmap2::UncheckedAdvice::DontNeed);
				}
			}
		}
	}

	pub fn thumbnail(&self, max: u32) -> Result<RgbaImage> {
		let scale = (f64::from(max) / f64::from(self.width.max(self.height))).min(1.0);
		let width = ((f64::from(self.width) * scale) as u32).max(1);
		let height = ((f64::from(self.height) * scale) as u32).max(1);
		let mut result = RgbaImage::new(width, height);
		let mut row = vec![0; self.width as usize * 4];
		for y in 0..height {
			self.read_row(
				(u64::from(y) * u64::from(self.height) / u64::from(height)) as u32,
				&mut row,
			)?;
			for x in 0..width {
				let sx = (u64::from(x) * u64::from(self.width) / u64::from(width)) as usize * 4;
				result
					.get_pixel_mut(x, y)
					.0
					.copy_from_slice(&row[sx..sx + 4]);
			}
			self.release_progress_pages();
		}
		self.release_resident_pages();
		Ok(result)
	}
}

fn frame_size(frame: &Frame) -> (u32, u32) {
	frame
		.transform
		.oriented_size(frame.format.width as u32, frame.format.height as u32)
}
