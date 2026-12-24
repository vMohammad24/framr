use crate::output::Transform;
use image::{ImageBuffer, Rgba};

pub fn apply_transform(
	image: ImageBuffer<Rgba<u8>, Vec<u8>>,
	transform: Transform,
) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
	match transform {
		Transform::_90 => image::imageops::rotate90(&image),
		Transform::_180 => image::imageops::rotate180(&image),
		Transform::_270 => image::imageops::rotate270(&image),
		Transform::Flipped => image::imageops::flip_horizontal(&image),
		Transform::Flipped90 => {
			let flipped = image::imageops::flip_horizontal(&image);
			image::imageops::rotate90(&flipped)
		}
		Transform::Flipped180 => {
			let flipped = image::imageops::flip_horizontal(&image);
			image::imageops::rotate180(&flipped)
		}
		Transform::Flipped270 => {
			let flipped = image::imageops::flip_horizontal(&image);
			image::imageops::rotate270(&flipped)
		}
		_ => image,
	}
}

impl Transform {
	pub(crate) fn oriented_size(self, w: u32, h: u32) -> (u32, u32) {
		if self.swaps_axes() { (h, w) } else { (w, h) }
	}

	pub(crate) fn swaps_axes(self) -> bool {
		matches!(
			self,
			Self::_90 | Self::_270 | Self::Flipped90 | Self::Flipped270
		)
	}

	pub(crate) fn source_pixel(self, x: u32, y: u32, w: u32, h: u32) -> (u32, u32) {
		match self {
			Self::Normal => (x, y),
			Self::_90 => (y, h - x),
			Self::_180 => (w - x, h - y),
			Self::_270 => (w - y, x),
			Self::Flipped => (w - x, y),
			Self::Flipped90 => (w - y, h - x),
			Self::Flipped180 => (x, h - y),
			Self::Flipped270 => (y, x),
		}
	}
}
