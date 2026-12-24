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
		self.read_rows(y, row)
	}

	/// Reads consecutive full-width RGBA rows beginning at `y`.
	pub fn read_rows(&self, y: u32, rows: &mut [u8]) -> Result<()> {
		let row_size = self.width as usize * 4;
		if row_size == 0 || !rows.len().is_multiple_of(row_size) || y > self.height {
			return Err(anyhow!("invalid screenshot rows"));
		}
		let count = rows.len() / row_size;
		if count > (self.height - y) as usize {
			return Err(anyhow!("invalid screenshot row range"));
		}
		if !matches!(&self.layers[..], [layer] if layer.x == 0 && layer.y == 0
			&& layer.width == self.width && layer.height == self.height)
		{
			rows.fill(0);
		}
		let end = y + count as u32;
		for layer in &self.layers {
			let top = y.max(layer.y);
			let bottom = end.min(layer.y + layer.height);
			let width_to_copy = layer.width.min(self.width.saturating_sub(layer.x));
			if top >= bottom || width_to_copy == 0 {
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
			let dest = &mut rows[(top - y) as usize * row_size..(bottom - y) as usize * row_size];
			let left = layer.x as usize * 4;
			let right = (layer.x + width_to_copy) as usize * 4;
			let first = top - layer.y;
			let last = bottom - layer.y - 1;
			let w = width as u32 - 1;
			let h = height as u32 - 1;
			if frame.transform.swaps_axes() {
				// Read a contiguous run of source pixels for each column of the output strip.
				for x in 0..width_to_copy {
					let (start, sy) = frame.transform.source_pixel(x, first, w, h);
					let (stop, _) = frame.transform.source_pixel(x, last, w, h);
					let offset = sy as usize * stride + start.min(stop) as usize * 4;
					let pixels = bytes[offset..offset + (bottom - top) as usize * 4]
						.as_chunks::<4>()
						.0;
					let column = left + x as usize * 4;
					let dest_rows = dest.chunks_exact_mut(row_size);
					if start <= stop {
						for (row, pixel) in dest_rows.zip(pixels) {
							row[column..column + 4].copy_from_slice(pixel);
						}
					} else {
						for (row, pixel) in dest_rows.zip(pixels.iter().rev()) {
							row[column..column + 4].copy_from_slice(pixel);
						}
					}
				}
			} else {
				let (stop, _) = frame.transform.source_pixel(width_to_copy - 1, first, w, h);
				for (y, row) in (first..=last).zip(dest.chunks_exact_mut(row_size)) {
					let (start, sy) = frame.transform.source_pixel(0, y, w, h);
					let offset = sy as usize * stride + start.min(stop) as usize * 4;
					let pixels = &bytes[offset..offset + right - left];
					let row = &mut row[left..right];
					if start <= stop {
						row.copy_from_slice(pixels);
					} else {
						for (dest, src) in row
							.as_chunks_mut::<4>()
							.0
							.iter_mut()
							.zip(pixels.as_chunks::<4>().0.iter().rev())
						{
							*dest = *src;
						}
					}
				}
			}
			for row in dest.chunks_exact_mut(row_size) {
				convert_to_rgba(&mut row[left..right], frame.format.format);
			}
		}
		Ok(())
	}

	pub fn release_resident_pages(&self) {
		self.release_pages(true);
	}

	pub fn release_progress_pages(&self) {
		self.release_pages(false);
	}

	/// Releases source pages for a strip that has already been read from a non-transposed image.
	pub fn release_rows(&self, y: u32, count: u32) {
		for layer in &self.layers {
			let top = y.max(layer.y);
			let bottom = y.saturating_add(count).min(layer.y + layer.height);
			let frame = &layer.frame;
			if top >= bottom || frame.transform.swaps_axes() {
				continue;
			}
			if let FrameData::SharedMemory(mapping) = &frame.data {
				let height = frame.format.height as u32;
				let (_, first) = frame
					.transform
					.source_pixel(0, top - layer.y, 0, height - 1);
				let (_, last) =
					frame
						.transform
						.source_pixel(0, bottom - layer.y - 1, 0, height - 1);
				let stride = frame.format.stride as usize;
				let offset = first.min(last) as usize * stride;
				let len = (bottom - top) as usize * stride;
				// The mapping is shared. Later reads still see the capture if a page overlaps a strip boundary.
				unsafe {
					let _ = mapping.unchecked_advise_range(
						memmap2::UncheckedAdvice::DontNeed,
						offset,
						len,
					);
				}
			}
		}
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
