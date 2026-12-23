use std::collections::VecDeque;

use anyhow::Result;
use cairo::{Context, Format, ImageSurface};
use image::RgbaImage;

use crate::config::SelectionConfig;
use crate::selection::{graphics, state::Tool};

const TILE_SIZE: u32 = 256;
const CACHE_TILES: usize = 64;

#[derive(Clone, Copy, PartialEq)]
enum Effect {
	Blur(f32),
	Pixelate(u32),
}

#[derive(Default)]
pub(super) struct EffectPreviews {
	tiles: VecDeque<(Effect, u32, u32, ImageSurface)>,
}

impl EffectPreviews {
	#[allow(clippy::too_many_arguments)]
	pub(super) fn paint(
		&mut self,
		cr: &Context,
		source: &RgbaImage,
		size: (u32, u32),
		(x, y, w, h): (f64, f64, f64, f64),
		tool: Tool,
		config: SelectionConfig,
		scale: f64,
	) -> Result<()> {
		let effect = if tool == Tool::Blur {
			Effect::Blur(config.blur_radius * scale as f32)
		} else {
			Effect::Pixelate(((config.pixelate_block_size as f64 * scale).round() as u32).max(1))
		};

		cr.save()?;
		cr.identity_matrix();
		cr.rectangle(x, y, w, h);
		cr.clip();
		let result = self.paint_tiles(cr, source, size, effect);
		cr.restore()?;
		result
	}

	fn paint_tiles(
		&mut self,
		cr: &Context,
		source: &RgbaImage,
		(width, height): (u32, u32),
		effect: Effect,
	) -> Result<()> {
		let (left, top, right, bottom) = cr.clip_extents()?;
		let left = (left.floor() as u32).min(width);
		let top = (top.floor() as u32).min(height);
		let right = (right.ceil() as u32).min(width);
		let bottom = (bottom.ceil() as u32).min(height);
		if left >= right || top >= bottom {
			return Ok(());
		}

		for y in (top / TILE_SIZE * TILE_SIZE..bottom).step_by(TILE_SIZE as usize) {
			for x in (left / TILE_SIZE * TILE_SIZE..right).step_by(TILE_SIZE as usize) {
				let w = TILE_SIZE.min(width - x);
				let h = TILE_SIZE.min(height - y);
				let tile = if let Some(index) = self
					.tiles
					.iter()
					.position(|tile| (tile.0, tile.1, tile.2) == (effect, x, y))
					&& let Some(tile) = self.tiles.remove(index)
				{
					tile
				} else {
					(
						effect,
						x,
						y,
						effect_tile(source, (width, height), (x, y, w, h), effect)?,
					)
				};
				cr.set_source_surface(&tile.3, f64::from(x), f64::from(y))?;
				cr.rectangle(f64::from(x), f64::from(y), f64::from(w), f64::from(h));
				cr.fill()?;
				self.tiles.push_front(tile);
				if self.tiles.len() > CACHE_TILES {
					self.tiles.pop_back();
				}
			}
		}
		Ok(())
	}
}

fn effect_tile(
	source: &RgbaImage,
	(width, height): (u32, u32),
	(x, y, w, h): (u32, u32, u32, u32),
	effect: Effect,
) -> Result<ImageSurface> {
	let (left, top, right, bottom) = match effect {
		Effect::Blur(radius) => {
			let margin = (radius.ceil() as u32).saturating_add(1).saturating_mul(3);
			(
				x.saturating_sub(margin),
				y.saturating_sub(margin),
				(x + w).saturating_add(margin).min(width),
				(y + h).saturating_add(margin).min(height),
			)
		}
		Effect::Pixelate(block) => (x / block * block, y / block * block, x + w, y + h),
	};
	let work_w = right - left;
	let work_h = bottom - top;
	let mut image = if (source.width(), source.height()) == (width, height) {
		image::imageops::crop_imm(source, left, top, work_w, work_h).to_image()
	} else {
		let sx = source.width() as f32 / width as f32;
		let sy = source.height() as f32 / height as f32;
		RgbaImage::from_fn(work_w, work_h, |dx, dy| {
			let x = (((left + dx) as f32 + 0.5) * sx) as u32;
			let y = (((top + dy) as f32 + 0.5) * sy) as u32;
			*source.get_pixel(x.min(source.width() - 1), y.min(source.height() - 1))
		})
	};
	match effect {
		Effect::Blur(radius) => graphics::apply_blur(&mut image, 0, 0, work_w, work_h, radius),
		Effect::Pixelate(block) => {
			graphics::apply_pixelate(&mut image, 0, 0, work_w, work_h, block as usize)
		}
	}
	let mut tile = image::imageops::crop_imm(&image, x - left, y - top, w, h).to_image();
	for pixel in tile.as_mut().as_chunks_mut::<4>().0 {
		pixel[3] = 255;
	}
	Ok(ImageSurface::create_for_data(
		tile.into_raw(),
		Format::ARgb32,
		w as i32,
		h as i32,
		(w * 4) as i32,
	)?)
}
