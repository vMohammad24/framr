use image::RgbaImage;
use smithay_client_toolkit::seat::keyboard::Keysym;

use crate::config::SelectionConfig;
use crate::selection::graphics;
use crate::selection::state::{Annotation, SelectionState};
use crate::selection::tools::{MouseButton, ToolBehavior};

use super::helpers::{begin_annotation, region_hit_test, try_pick_annotation, two_point_motion};

pub struct PixelateTool;

impl ToolBehavior for PixelateTool {
	fn icon(&self) -> &'static str {
		"󰋁"
	}

	fn tooltip(&self) -> &'static str {
		"Pixelate Area"
	}

	fn keys(&self) -> Vec<Keysym> {
		vec![Keysym::_6, Keysym::p, Keysym::P]
	}

	fn on_press(
		&self,
		state: &mut SelectionState,
		global_pos: (f64, f64),
		_local_pos: (f64, f64),
		_button: MouseButton,
		ctrl_pressed: bool,
		_config: &SelectionConfig,
	) {
		if ctrl_pressed {
			try_pick_annotation(state, global_pos);
			return;
		}
		begin_annotation(state, global_pos);
	}

	fn on_motion(
		&self,
		state: &mut SelectionState,
		global_pos: (f64, f64),
		_shift_pressed: bool,
		_alt_pressed: bool,
	) {
		two_point_motion(state, global_pos);
	}

	fn hit_test(&self, ann: &Annotation, point: (f64, f64), _threshold: f64) -> bool {
		region_hit_test(ann, point)
	}

	fn apply_effect(
		&self,
		img: &mut RgbaImage,
		ann: &Annotation,
		layout: &graphics::EffectLayout<'_>,
		config: &SelectionConfig,
	) {
		let Some(rect) = layout.region(ann) else {
			return;
		};
		let x = rect.x - layout.origin.0;
		let y = rect.y - layout.origin.1;
		let (scale_x, scale_y) = layout.scale;
		let scaled_block = ((config.pixelate_block_size as f64 * (scale_x + scale_y) * 0.5).round()
			as usize)
			.max(1);
		graphics::apply_pixelate(img, x, y, rect.w, rect.h, scaled_block);
	}

	fn is_region_effect(&self) -> bool {
		true
	}
}
