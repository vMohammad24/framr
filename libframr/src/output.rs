use image::RgbaImage;
use std::fmt;

#[repr(transparent)]
#[derive(Clone, Debug)]
pub struct BgraImage(pub RgbaImage);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transform {
	#[default]
	Normal,
	_90,
	_180,
	_270,
	Flipped,
	Flipped90,
	Flipped180,
	Flipped270,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
	Argb8888,
	Xrgb8888,
	Abgr8888,
	Xbgr8888,
	Abgr2101010,
	Xbgr2101010,
}

impl PixelFormat {
	pub const fn bytes_per_pixel(self) -> usize {
		match self {
			Self::Argb8888
			| Self::Xrgb8888
			| Self::Abgr8888
			| Self::Xbgr8888
			| Self::Abgr2101010
			| Self::Xbgr2101010 => 4,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
	pub x: i32,
	pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
	pub width: u32,
	pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalRegion {
	pub position: Position,
	pub size: Size,
}

impl LogicalRegion {
	pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
		Self {
			position: Position { x, y },
			size: Size { width, height },
		}
	}

	pub(crate) fn intersection(&self, other: &Self) -> Option<Self> {
		let x = self.position.x.max(other.position.x);
		let y = self.position.y.max(other.position.y);
		let right = (i64::from(self.position.x) + i64::from(self.size.width))
			.min(i64::from(other.position.x) + i64::from(other.size.width));
		let bottom = (i64::from(self.position.y) + i64::from(self.size.height))
			.min(i64::from(other.position.y) + i64::from(other.size.height));

		(right > i64::from(x) && bottom > i64::from(y)).then(|| {
			Self::new(
				x,
				y,
				(right - i64::from(x)) as u32,
				(bottom - i64::from(y)) as u32,
			)
		})
	}
}

#[derive(Debug, Clone)]
pub struct OutputInfo {
	pub id: usize,
	pub name: String,
	pub description: String,
	pub logical_position: Position,
	pub logical_size: Size,
	pub physical_size: Size,
	pub transform: Transform,
	pub scale: i32,
}

impl OutputInfo {
	pub fn contains(&self, region: &LogicalRegion) -> bool {
		let ox = self.logical_position.x;
		let oy = self.logical_position.y;
		let ow = self.logical_size.width as i32;
		let oh = self.logical_size.height as i32;
		region.position.x >= ox
			&& region.position.y >= oy
			&& region.position.x + region.size.width as i32 <= ox + ow
			&& region.position.y + region.size.height as i32 <= oy + oh
	}

	pub fn intersects(&self, region: &LogicalRegion) -> bool {
		let ox = self.logical_position.x;
		let oy = self.logical_position.y;
		let ow = self.logical_size.width as i32;
		let oh = self.logical_size.height as i32;
		region.position.x < ox + ow
			&& region.position.x + region.size.width as i32 > ox
			&& region.position.y < oy + oh
			&& region.position.y + region.size.height as i32 > oy
	}
}

pub fn bounding_region(outputs: &[OutputInfo]) -> Option<LogicalRegion> {
	let first = outputs.first()?;
	let mut min_x = first.logical_position.x;
	let mut min_y = first.logical_position.y;
	let mut max_x = min_x;
	let mut max_y = min_y;
	for o in outputs {
		min_x = min_x.min(o.logical_position.x);
		min_y = min_y.min(o.logical_position.y);
		max_x = max_x.max(o.logical_position.x + o.logical_size.width as i32);
		max_y = max_y.max(o.logical_position.y + o.logical_size.height as i32);
	}
	Some(LogicalRegion {
		position: Position { x: min_x, y: min_y },
		size: Size {
			width: (max_x - min_x) as u32,
			height: (max_y - min_y) as u32,
		},
	})
}

impl fmt::Display for OutputInfo {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{} ({}x{}+{}+{})",
			self.name,
			self.logical_size.width,
			self.logical_size.height,
			self.logical_position.x,
			self.logical_position.y
		)
	}
}

#[derive(Debug, Clone, Copy)]
pub struct FrameFormat {
	pub format: PixelFormat,
	pub width: i32,
	pub height: i32,
	pub stride: i32,
}

impl FrameFormat {
	pub fn byte_size(&self) -> usize {
		(self.stride * self.height) as usize
	}
}
