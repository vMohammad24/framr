use cairo::Context;
use image::RgbaImage;
use smithay_client_toolkit::seat::keyboard::Keysym;

use crate::config::SelectionConfig;
use crate::selection::backend::wayland::SurfaceData;
use crate::selection::graphics;
use crate::selection::state::{Annotation, SelectionState};
use crate::selection::tools::{MouseButton, ToolBehavior};

use super::helpers::{
	begin_annotation, region_hit_test, region_rect, try_pick_annotation, two_point_motion,
};

pub struct HighlightTool;

impl ToolBehavior for HighlightTool {
	fn icon(&self) -> &'static str {
		"󰸱"
	}

	fn tooltip(&self) -> &'static str {
		"Highlight Area"
	}

	fn keys(&self) -> Vec<Keysym> {
		vec![Keysym::_7, Keysym::h, Keysym::H]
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
		graphics::apply_highlight(img, x, y, rect.w, rect.h, config.highlight_color);
	}

	fn is_region_effect(&self) -> bool {
		true
	}

	fn render(
		&self,
		cr: &Context,
		ann: &Annotation,
		surface_data: &SurfaceData,
		config: &SelectionConfig,
	) {
		let offset_x = surface_data.output.logical_position.x as f64;
		let offset_y = surface_data.output.logical_position.y as f64;
		if let Some((x, y, w, h)) = region_rect(ann, offset_x, offset_y) {
			graphics::set_source_color(cr, config.highlight_color);
			cr.rectangle(x, y, w, h);
			if let Err(e) = cr.fill() {
				eprintln!("failed to fill: {}", e);
			}
		}
	}
}
