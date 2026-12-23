use anyhow::{Result, anyhow};
use cairo::{
	Content, Context, FillRule, Format, ImageSurface, RecordingSurface, RectangleInt, Region,
	RegionOverlap,
};
use libframr::OutputInfo;
use pangocairo::functions::{create_layout, show_layout};
use smithay_client_toolkit::{
	delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
	delegate_registry, delegate_seat, delegate_shm,
	output::{OutputHandler, OutputState},
	registry::{ProvidesRegistryState, RegistryHandler, RegistryState},
	seat::{
		Capability, SeatHandler, SeatState,
		keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
		pointer::cursor_shape::CursorShapeManager,
		pointer::{PointerEvent, PointerEventKind, PointerHandler},
	},
	shell::{
		WaylandSurface,
		wlr_layer::{LayerShell, LayerShellHandler, LayerSurface},
	},
	shm::{
		Shm, ShmHandler,
		slot::{Buffer, SlotPool},
	},
};
use std::sync::{Arc, Mutex};
use wayland_client::protocol::{
	wl_keyboard::{self, WlKeyboard},
	wl_output, wl_pointer, wl_seat, wl_shm,
	wl_surface::{self, WlSurface},
};
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
	Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;

use crate::config::{Color, SelectionConfig};
use crate::selection::effects::EffectPreviews;
use crate::selection::{
	graphics,
	state::{Annotation, SelectionRegion, SelectionState, Tool},
};

fn clip_to_buffer(
	x0: f64,
	y0: f64,
	x1: f64,
	y1: f64,
	buffer: RectangleInt,
) -> Option<RectangleInt> {
	let x0 = (x0 as i32).clamp(0, buffer.width());
	let y0 = (y0 as i32).clamp(0, buffer.height());
	let x1 = (x1 as i32).clamp(0, buffer.width());
	let y1 = (y1 as i32).clamp(0, buffer.height());
	(x0 < x1 && y0 < y1).then(|| RectangleInt::new(x0, y0, x1 - x0, y1 - y0))
}

#[inline]
fn is_integral(v: f64) -> bool {
	(v - v.round()).abs() < 1e-4
}

#[inline]
fn dim_bgra_slice(dst: &mut [u8], src: &[u8], bg: Color) {
	let alpha = bg.a as u16;
	if alpha == 0 {
		dst.copy_from_slice(src);
		return;
	}
	if alpha == 255 {
		let px = [bg.b, bg.g, bg.r, 255];
		for d in dst.chunks_exact_mut(4) {
			d.copy_from_slice(&px);
		}
		return;
	}
	let inv_a = 255 - alpha;
	let b_pre = (bg.b as u16 * alpha + 127) / 255;
	let g_pre = (bg.g as u16 * alpha + 127) / 255;
	let r_pre = (bg.r as u16 * alpha + 127) / 255;
	for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
		d[0] = (b_pre + (s[0] as u16 * inv_a + 127) / 255) as u8;
		d[1] = (g_pre + (s[1] as u16 * inv_a + 127) / 255) as u8;
		d[2] = (r_pre + (s[2] as u16 * inv_a + 127) / 255) as u8;
		d[3] = 255;
	}
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn copy_or_dim_span(
	dst_row: &mut [u8],
	src_row: &[u8],
	src_w: usize,
	dst_w: usize,
	x_start: usize,
	x_end: usize,
	bg: Option<Color>,
) {
	if x_start >= x_end {
		return;
	}
	let dst_span = &mut dst_row[x_start * 4..x_end * 4];
	if src_w == dst_w {
		let src_span = &src_row[x_start * 4..x_end * 4];
		match bg {
			Some(color) => dim_bgra_slice(dst_span, src_span, color),
			None => dst_span.copy_from_slice(src_span),
		}
		return;
	}

	match bg {
		None => {
			if src_w == dst_w * 2 {
				for (d, x) in dst_span.chunks_exact_mut(4).zip(x_start..x_end) {
					let s_idx = x * 8;
					d.copy_from_slice(&src_row[s_idx..s_idx + 4]);
				}
			} else {
				for (d, x) in dst_span.chunks_exact_mut(4).zip(x_start..x_end) {
					let sx = (x * src_w / dst_w).min(src_w.saturating_sub(1));
					let s_idx = sx * 4;
					d.copy_from_slice(&src_row[s_idx..s_idx + 4]);
				}
			}
		}
		Some(color) => {
			let alpha = color.a as u16;
			if alpha == 0 {
				copy_or_dim_span(dst_row, src_row, src_w, dst_w, x_start, x_end, None);
				return;
			}
			if alpha == 255 {
				let px = [color.b, color.g, color.r, 255];
				for d in dst_span.chunks_exact_mut(4) {
					d.copy_from_slice(&px);
				}
				return;
			}
			let inv_a = 255 - alpha;
			let b_pre = (color.b as u16 * alpha + 127) / 255;
			let g_pre = (color.g as u16 * alpha + 127) / 255;
			let r_pre = (color.r as u16 * alpha + 127) / 255;
			if src_w == dst_w * 2 {
				for (d, x) in dst_span.chunks_exact_mut(4).zip(x_start..x_end) {
					let s = &src_row[x * 8..x * 8 + 4];
					d[0] = (b_pre + (s[0] as u16 * inv_a + 127) / 255) as u8;
					d[1] = (g_pre + (s[1] as u16 * inv_a + 127) / 255) as u8;
					d[2] = (r_pre + (s[2] as u16 * inv_a + 127) / 255) as u8;
					d[3] = 255;
				}
			} else {
				for (d, x) in dst_span.chunks_exact_mut(4).zip(x_start..x_end) {
					let sx = (x * src_w / dst_w).min(src_w.saturating_sub(1));
					let s = &src_row[sx * 4..sx * 4 + 4];
					d[0] = (b_pre + (s[0] as u16 * inv_a + 127) / 255) as u8;
					d[1] = (g_pre + (s[1] as u16 * inv_a + 127) / 255) as u8;
					d[2] = (r_pre + (s[2] as u16 * inv_a + 127) / 255) as u8;
					d[3] = 255;
				}
			}
		}
	}
}

/// Pre-renders the toolbar icon strip on a background thread during screen capture so that
/// cold Fontconfig/Pango initialization is completely hidden behind the Wayland vblank wait.
pub fn prerender_toolbar_icons(config: &SelectionConfig) -> Option<(Vec<u8>, i32, i32)> {
	if !config.show_toolbar {
		return None;
	}
	let tools = Tool::all();
	let item_w = config.toolbar_item_width;
	let h = config.toolbar_height;
	let total_w = item_w * tools.len() as f64;
	let icons_w = (total_w.ceil() as i32).max(1);
	let icons_h = (h.ceil() as i32).max(1);
	let stride = icons_w * 4;
	let mut buf = vec![0u8; (stride * icons_h) as usize];
	{
		let surface = unsafe {
			ImageSurface::create_for_data_unsafe(
				buf.as_mut_ptr(),
				Format::ARgb32,
				icons_w,
				icons_h,
				stride,
			)
		}
		.ok()?;
		let icon_cr = Context::new(&surface).ok()?;
		icon_cr.set_source_rgb(1.0, 1.0, 1.0);
		let layout = create_layout(&icon_cr);
		let font = pango::FontDescription::from_string("system-ui 18");
		layout.set_font_description(Some(&font));

		for (i, tool) in tools.iter().enumerate() {
			let icon = tool.behavior().icon();
			let tx = i as f64 * item_w;
			layout.set_text(icon);
			let (_, logical_rect) = layout.pixel_extents();
			let icon_w = logical_rect.width() as f64;
			let icon_h = logical_rect.height() as f64;
			icon_cr.move_to(tx + (item_w - icon_w) / 2.0, (h - icon_h) / 2.0);
			show_layout(&icon_cr, &layout);
		}
		surface.flush();
	}
	Some((buf, icons_w, icons_h))
}

#[derive(PartialEq)]
pub(in crate::selection) struct Overlay {
	regions: Vec<SelectionRegion>,
	draft: Option<SelectionRegion>,
	selected_region: Option<usize>,
	toolbar: Option<(Tool, Option<usize>)>,
	fast_dimmed: bool,
}

pub(in crate::selection) struct AnnotationPreview {
	annotation: Annotation,
	selected: bool,
	ink: RecordingSurface,
	bounds: Option<RectangleInt>,
}

fn recording_bounds(surface: &RecordingSurface, buffer: RectangleInt) -> Option<RectangleInt> {
	let (x, y, w, h) = surface.ink_extents();
	clip_to_buffer(x.floor(), y.floor(), (x + w).ceil(), (y + h).ceil(), buffer)
}

pub struct SurfaceData {
	pub output: OutputInfo,
	pub cached_toolbar_icons: Option<ImageSurface>,
	pub dimmed_background: Option<Vec<u8>>,
	pub(in crate::selection) rendered_overlay: Option<(Overlay, Region)>,
	pub(in crate::selection) annotation_previews: Vec<AnnotationPreview>,
	pub damage: Region,
	pub(in crate::selection) effect_previews: EffectPreviews,
	pub _layer: LayerSurface,
	pub wl_surface: WlSurface,
	pub _viewport: Option<WpViewport>,
	pub dimensions: (u32, u32),
	pub buffer_dimensions: (u32, u32),
	pub scale: (f64, f64),
	pub slot: Option<Buffer>,
	pub configured: bool,
	pub canvas_ready: bool,
	pub waiting_for_frame: bool,
	pub redraw_pending: bool,
}

pub struct AppState {
	pub registry_state: RegistryState,
	pub output_state: OutputState,
	pub compositor_state: smithay_client_toolkit::compositor::CompositorState,
	pub shm_state: Shm,
	pub layer_shell: LayerShell,
	pub seat_state: SeatState,
	pub pool: SlotPool,
	pub cursor_shape_manager: Option<CursorShapeManager>,

	pub surfaces: Vec<SurfaceData>,
	pub state: Arc<Mutex<SelectionState>>,

	pub exit: bool,
	pub modifiers: Modifiers,
	pub cursor_shape_device: Option<WpCursorShapeDeviceV1>,
}

impl AppState {
	pub fn render_canvas(&mut self, surface_index: usize, state: &SelectionState) -> Result<bool> {
		let surface_data = &mut self.surfaces[surface_index];
		let (width, height) = surface_data.dimensions;
		let (buf_w, buf_h) = surface_data.buffer_dimensions;
		let (scale_x, scale_y) = surface_data.scale;
		let stride = buf_w as i32 * 4;

		if surface_data.slot.is_none() {
			let (buffer, _) = self
				.pool
				.create_buffer(buf_w as i32, buf_h as i32, stride, wl_shm::Format::Xrgb8888)
				.map_err(|e| anyhow!("failed to create buffer: {}", e))?;
			surface_data.slot = Some(buffer);
		}

		let Some(buffer) = surface_data.slot.as_ref() else {
			return Ok(false);
		};
		let Some(canvas) = self.pool.canvas(buffer) else {
			return Ok(false);
		};
		let source = &state.source_images[surface_index].1.0;
		let src_raw = source.as_raw();
		let src_w = source.width() as usize;
		let src_h = source.height() as usize;
		let src_stride = src_w * 4;
		let dst_w = buf_w as usize;
		let dst_h = buf_h as usize;
		let stride_usize = stride as usize;

		let draft_region = state
			.start
			.map(|start| SelectionRegion::new(start, state.end.unwrap_or(state.current)));
		let extra_region = if let Some(region) = draft_region.filter(|region| region.is_valid()) {
			Some(region)
		} else if state.active_tool == Tool::Select
			&& !state.is_dragging
			&& !state
				.regions
				.iter()
				.any(|region| region.contains(state.current))
			&& let Some(hovered_idx) = state.hovered_window
			&& let Some(win) = state.windows.get(hovered_idx)
		{
			Some(SelectionRegion::new(
				(win.x as f64, win.y as f64),
				((win.x + win.width) as f64, (win.y + win.height) as f64),
			))
		} else {
			None
		};

		let offset_x = surface_data.output.logical_position.x as f64;
		let offset_y = surface_data.output.logical_position.y as f64;

		let can_use_fast_dimmed = state.annotations.is_empty()
			&& state.regions.iter().copied().chain(extra_region).all(|r| {
				is_integral(r.start.0 - offset_x)
					&& is_integral(r.start.1 - offset_y)
					&& is_integral(r.end.0 - offset_x)
					&& is_integral(r.end.1 - offset_y)
			});

		let map_y = |y: usize| -> usize {
			if src_h == dst_h {
				y
			} else if src_h == dst_h * 2 {
				y * 2
			} else {
				(y * src_h / dst_h.max(1)).min(src_h.saturating_sub(1))
			}
		};

		let full = RectangleInt::new(0, 0, buf_w as i32, buf_h as i32);
		let copy_source = |canvas: &mut [u8], region: &Region| {
			for i in 0..region.num_rectangles() {
				let rect = region.rectangle(i);
				for y in rect.y() as usize..(rect.y() + rect.height()) as usize {
					let sy = map_y(y);
					copy_or_dim_span(
						&mut canvas[y * stride_usize..(y + 1) * stride_usize],
						&src_raw[sy * src_stride..(sy + 1) * src_stride],
						src_w,
						dst_w,
						rect.x() as usize,
						(rect.x() + rect.width()) as usize,
						None,
					);
				}
			}
		};
		let toolbar = state.config.show_toolbar.then(|| {
			let mouse = (state.current.0 - offset_x, state.current.1 - offset_y);
			(
				state.active_tool,
				Self::toolbar_hover(width as f64, mouse, &state.config),
			)
		});
		let selection = RecordingSurface::create(Content::ColorAlpha, None)?;
		let cr = Context::new(&selection)?;
		cr.scale(scale_x, scale_y);
		Self::draw_regions(&cr, state, extra_region, offset_x, offset_y)?;
		let mut decorations = vec![selection];
		if let Some((tool, hovered)) = toolbar {
			let toolbar = RecordingSurface::create(Content::ColorAlpha, None)?;
			let cr = Context::new(&toolbar)?;
			cr.scale(scale_x, scale_y);
			Self::draw_toolbar(
				&cr,
				width as f64,
				tool,
				hovered,
				&state.config,
				&mut surface_data.cached_toolbar_icons,
				surface_data.scale,
			);
			decorations.push(toolbar);
		}

		let mut selections = Vec::new();
		for region in state.regions.iter().copied().chain(extra_region) {
			let x0 = (region.start.0 - offset_x) * scale_x;
			let y0 = (region.start.1 - offset_y) * scale_y;
			let x1 = (region.end.0 - offset_x) * scale_x;
			let y1 = (region.end.1 - offset_y) * scale_y;
			let rect = if can_use_fast_dimmed {
				clip_to_buffer(x0.round(), y0.round(), x1.round(), y1.round(), full)
			} else {
				clip_to_buffer(x0.floor(), y0.floor(), x1.ceil(), y1.ceil(), full)
			};
			if let Some(rect) = rect {
				selections.push(rect);
			}
		}

		let damage = Self::annotation_damage(surface_data, state, full)?;
		let overlay_changed = surface_data
			.rendered_overlay
			.as_ref()
			.is_none_or(|(overlay, _)| {
				overlay.regions != state.regions
					|| overlay.draft != extra_region
					|| overlay.selected_region != state.selected_region
					|| overlay.toolbar != toolbar
					|| overlay.fast_dimmed != can_use_fast_dimmed
			});
		if overlay_changed {
			let bounds = Region::create_rectangles(&selections);
			for surface in &decorations {
				if let Some(rect) = recording_bounds(surface, full) {
					bounds.union_rectangle(&rect)?;
				}
			}
			match &surface_data.rendered_overlay {
				Some((old, previous)) if old.fast_dimmed == can_use_fast_dimmed => {
					damage.union(previous)?;
					damage.union(&bounds)?;
				}
				_ => damage.union_rectangle(&full)?,
			}
			surface_data.rendered_overlay = Some((
				Overlay {
					regions: state.regions.clone(),
					draft: extra_region,
					selected_region: state.selected_region,
					toolbar,
					fast_dimmed: can_use_fast_dimmed,
				},
				bounds,
			));
		}

		if can_use_fast_dimmed {
			let dimmed = surface_data.dimmed_background.get_or_insert_with(|| {
				let mut dimmed = vec![0; canvas.len()];
				let bg = state.config.background_color;
				if src_w == dst_w && src_h == dst_h {
					dim_bgra_slice(&mut dimmed, src_raw, bg);
				} else {
					for y in 0..dst_h {
						let sy = map_y(y);
						copy_or_dim_span(
							&mut dimmed[y * stride_usize..(y + 1) * stride_usize],
							&src_raw[sy * src_stride..(sy + 1) * src_stride],
							src_w,
							dst_w,
							0,
							dst_w,
							Some(bg),
						);
					}
				}
				dimmed
			});
			let visible = Region::create_rectangles(&selections);
			visible.intersect(&damage)?;
			let restore = damage.copy();
			restore.subtract(&visible)?;
			for i in 0..restore.num_rectangles() {
				let rect = restore.rectangle(i);
				for y in rect.y() as usize..(rect.y() + rect.height()) as usize {
					let start = y * stride_usize + rect.x() as usize * 4;
					let end = start + rect.width() as usize * 4;
					canvas[start..end].copy_from_slice(&dimmed[start..end]);
				}
			}
			copy_source(canvas, &visible);
		} else {
			copy_source(canvas, &damage);
		}

		let scratch = unsafe {
			ImageSurface::create_for_data_unsafe(
				canvas.as_mut_ptr(),
				Format::ARgb32,
				buf_w as i32,
				buf_h as i32,
				stride,
			)
		}
		.map_err(|e| anyhow!("failed to create Cairo buffer surface: {e}"))?;
		scratch.mark_dirty();

		{
			let cr = Context::new(&scratch)?;
			for i in 0..damage.num_rectangles() {
				let rect = damage.rectangle(i);
				cr.rectangle(
					f64::from(rect.x()),
					f64::from(rect.y()),
					f64::from(rect.width()),
					f64::from(rect.height()),
				);
			}
			cr.clip();
			for preview in &surface_data.annotation_previews {
				let Some(bounds) = preview.bounds else {
					continue;
				};
				if damage.contains_rectangle(&bounds) == RegionOverlap::Out {
					continue;
				}
				let ann = &preview.annotation;
				if matches!(ann.tool, Tool::Blur | Tool::Pixelate)
					&& let Some(rect) = Self::effect_rect(ann, surface_data)
				{
					surface_data.effect_previews.paint(
						&cr,
						source,
						(buf_w, buf_h),
						rect,
						ann.tool,
						state.config,
						(scale_x + scale_y) * 0.5,
					)?;
				}
				cr.set_source_surface(&preview.ink, 0.0, 0.0)?;
				cr.paint()?;
			}
			if !can_use_fast_dimmed {
				cr.scale(scale_x, scale_y);
				Self::dim_outside_regions(
					&cr,
					state,
					extra_region,
					(offset_x, offset_y),
					(width, height),
				)?;
				cr.identity_matrix();
			}
			for surface in &decorations {
				cr.set_source_surface(surface, 0.0, 0.0)?;
				cr.paint()?;
			}
		}

		scratch.flush();
		drop(scratch);

		surface_data.damage.union(&damage)?;
		surface_data.canvas_ready = true;
		Ok(true)
	}

	pub fn commit_surface(&mut self, surface_index: usize, qh: &QueueHandle<Self>) -> bool {
		let surface_data = &mut self.surfaces[surface_index];
		if !surface_data.configured || !surface_data.canvas_ready {
			return false;
		}
		let Some(buffer) = surface_data.slot.as_ref() else {
			return false;
		};
		let (width, height) = surface_data.dimensions;

		surface_data
			.wl_surface
			.attach(Some(buffer.wl_buffer()), 0, 0);
		if surface_data.wl_surface.version() >= 4 {
			for i in 0..surface_data.damage.num_rectangles() {
				let rect = surface_data.damage.rectangle(i);
				surface_data.wl_surface.damage_buffer(
					rect.x(),
					rect.y(),
					rect.width(),
					rect.height(),
				);
			}
		} else {
			surface_data
				.wl_surface
				.damage(0, 0, width as i32, height as i32);
		}
		surface_data.damage = Region::create();

		surface_data
			.wl_surface
			.frame(qh, surface_data.wl_surface.clone());

		surface_data.wl_surface.commit();
		surface_data.waiting_for_frame = true;
		surface_data.redraw_pending = false;
		surface_data.canvas_ready = false;
		true
	}

	pub fn draw(
		&mut self,
		surface_index: usize,
		state: &SelectionState,
		qh: &QueueHandle<Self>,
	) -> Result<bool> {
		if !self.surfaces[surface_index].configured {
			return Ok(false);
		}
		if !self.surfaces[surface_index].canvas_ready
			&& !self.render_canvas(surface_index, state)?
		{
			return Ok(false);
		}
		Ok(self.commit_surface(surface_index, qh))
	}

	fn effect_rect(ann: &Annotation, surface: &SurfaceData) -> Option<(f64, f64, f64, f64)> {
		let region = ann.rectangular_region()?;
		let (sx, sy) = surface.scale;
		Some((
			(region.start.0 - f64::from(surface.output.logical_position.x)) * sx,
			(region.start.1 - f64::from(surface.output.logical_position.y)) * sy,
			region.width() * sx,
			region.height() * sy,
		))
	}

	fn annotation_damage(
		surface: &mut SurfaceData,
		state: &SelectionState,
		full: RectangleInt,
	) -> Result<Region> {
		let damage = Region::create();
		for preview in surface.annotation_previews.drain(
			state
				.annotations
				.len()
				.min(surface.annotation_previews.len())..,
		) {
			if let Some(bounds) = preview.bounds {
				damage.union_rectangle(&bounds)?;
			}
		}
		for (index, ann) in state.annotations.iter().enumerate() {
			let selected = Some(index) == state.selected_annotation;
			if let Some(previous) = surface.annotation_previews.get(index) {
				if previous.selected == selected && previous.annotation == *ann {
					continue;
				}
				if let Some(bounds) = previous.bounds {
					damage.union_rectangle(&bounds)?;
				}
			}
			let ink = RecordingSurface::create(Content::ColorAlpha, None)?;
			let cr = Context::new(&ink)?;
			cr.scale(surface.scale.0, surface.scale.1);
			let effect = matches!(ann.tool, Tool::Blur | Tool::Pixelate);
			if !effect {
				ann.tool.behavior().render(&cr, ann, surface, &state.config);
			}
			if selected {
				Self::draw_annotation_outline(&cr, ann, &surface.output);
			}
			let layer = Region::create();
			if let Some(rect) = recording_bounds(&ink, full) {
				layer.union_rectangle(&rect)?;
			}
			if effect
				&& let Some((x, y, w, h)) = Self::effect_rect(ann, surface)
				&& let Some(rect) =
					clip_to_buffer(x.floor(), y.floor(), (x + w).ceil(), (y + h).ceil(), full)
			{
				layer.union_rectangle(&rect)?;
			}
			let bounds = (!layer.is_empty()).then(|| {
				let bounds = RectangleInt::new(0, 0, 0, 0);
				layer.extents(&bounds);
				bounds
			});
			if let Some(bounds) = bounds {
				damage.union_rectangle(&bounds)?;
			}
			let preview = AnnotationPreview {
				annotation: ann.clone(),
				selected,
				ink,
				bounds,
			};
			if let Some(slot) = surface.annotation_previews.get_mut(index) {
				*slot = preview;
			} else {
				surface.annotation_previews.push(preview);
			}
		}
		Ok(damage)
	}

	fn draw_annotation_outline(cr: &Context, ann: &Annotation, output: &OutputInfo) {
		let offset_x = f64::from(output.logical_position.x);
		let offset_y = f64::from(output.logical_position.y);
		cr.set_source_rgba(1.0, 1.0, 1.0, 0.5);
		cr.set_dash(&[5.0, 5.0], 0.0);
		cr.set_line_width(1.0);

		if ann.tool == Tool::Circle && ann.points.len() >= 2 {
			let x1 = ann.points[0].0 - offset_x;
			let y1 = ann.points[0].1 - offset_y;
			let x2 = ann.points[1].0 - offset_x;
			let y2 = ann.points[1].1 - offset_y;
			let center = ((x1 + x2) * 0.5, (y1 + y2) * 0.5);
			let radii = ((x2 - x1).abs() * 0.5 + 2.0, (y2 - y1).abs() * 0.5 + 2.0);
			match cr.save() {
				Ok(()) => {
					cr.translate(center.0, center.1);
					cr.scale(radii.0, radii.1);
					cr.arc(0.0, 0.0, 1.0, 0.0, 2.0 * std::f64::consts::PI);
					match cr.restore() {
						Ok(()) => {
							if let Err(e) = cr.stroke() {
								eprintln!("failed to stroke selected ellipse: {e}");
							}
						}
						Err(e) => eprintln!("failed to restore cairo state: {e}"),
					}
				}
				Err(e) => eprintln!("failed to save cairo state: {e}"),
			}
		} else if !ann.points.is_empty() {
			let mut min_x = ann.points[0].0;
			let mut min_y = ann.points[0].1;
			let mut max_x = ann.points[0].0;
			let mut max_y = ann.points[0].1;
			for p in &ann.points[1..] {
				min_x = min_x.min(p.0);
				min_y = min_y.min(p.1);
				max_x = max_x.max(p.0);
				max_y = max_y.max(p.1);
			}
			cr.rectangle(
				min_x - offset_x - 5.0,
				min_y - offset_y - 5.0,
				max_x - min_x + 10.0,
				max_y - min_y + 10.0,
			);
			cr.stroke().ok();

			if ann.tool == Tool::SmartFill
				&& let Some(region) = ann.rectangular_region()
			{
				cr.set_dash(&[], 0.0);
				for (_, handle) in region.handle_positions() {
					let handle_x = handle.0 - offset_x;
					let handle_y = handle.1 - offset_y;
					cr.set_source_rgba(0.0, 0.0, 0.0, 0.8);
					cr.rectangle(handle_x - 4.0, handle_y - 4.0, 8.0, 8.0);
					cr.fill().ok();
					cr.set_source_rgb(1.0, 1.0, 1.0);
					cr.rectangle(handle_x - 2.0, handle_y - 2.0, 4.0, 4.0);
					cr.fill().ok();
				}
			}
		}
		cr.set_dash(&[], 0.0);
	}

	fn dim_outside_regions(
		cr: &Context,
		state: &SelectionState,
		extra_region: Option<SelectionRegion>,
		(offset_x, offset_y): (f64, f64),
		(width, height): (u32, u32),
	) -> Result<()> {
		cr.save()
			.map_err(|e| anyhow!("failed to save selection clipping state: {}", e))?;
		cr.set_fill_rule(FillRule::EvenOdd);
		for region in state.regions.iter().copied().chain(extra_region) {
			let rx0 = (region.start.0 - offset_x).clamp(0.0, width as f64);
			let ry0 = (region.start.1 - offset_y).clamp(0.0, height as f64);
			let rx1 = (region.end.0 - offset_x).clamp(0.0, width as f64);
			let ry1 = (region.end.1 - offset_y).clamp(0.0, height as f64);
			if rx0 < rx1 && ry0 < ry1 {
				cr.rectangle(0.0, 0.0, width as f64, height as f64);
				cr.rectangle(rx0, ry0, rx1 - rx0, ry1 - ry0);
				cr.clip();
			}
		}
		cr.set_fill_rule(FillRule::Winding);
		graphics::set_source_color(cr, state.config.background_color);
		cr.rectangle(0.0, 0.0, width as f64, height as f64);
		cr.fill()
			.map_err(|e| anyhow!("failed to fill selection background: {}", e))?;
		cr.restore()
			.map_err(|e| anyhow!("failed to restore selection clipping state: {}", e))?;
		Ok(())
	}

	fn draw_regions(
		cr: &Context,
		state: &SelectionState,
		extra_region: Option<SelectionRegion>,
		offset_x: f64,
		offset_y: f64,
	) -> Result<()> {
		let dim_layout = create_layout(cr);
		for (idx, region) in state
			.regions
			.iter()
			.copied()
			.chain(extra_region)
			.enumerate()
		{
			let x = region.start.0 - offset_x;
			let y = region.start.1 - offset_y;
			let w = region.width();
			let h = region.height();

			graphics::set_source_color(cr, state.config.border_color);
			cr.set_line_width(state.config.border_width);
			cr.rectangle(x, y, w, h);
			cr.stroke()
				.map_err(|e| anyhow!("failed to stroke selection: {}", e))?;

			let dim_text = format!("{}x{}", w as u32, h as u32);
			dim_layout.set_text(&dim_text);
			cr.set_source_rgb(1.0, 1.0, 1.0);
			cr.move_to(x, y - 20.0);
			show_layout(cr, &dim_layout);

			if state.config.multi_region_mode && Some(idx) == state.selected_region {
				for (_, handle) in region.handle_positions() {
					let handle_x = handle.0 - offset_x;
					let handle_y = handle.1 - offset_y;
					graphics::set_source_color(cr, state.config.border_color);
					cr.rectangle(handle_x - 4.0, handle_y - 4.0, 8.0, 8.0);
					cr.fill().ok();
					cr.set_source_rgb(1.0, 1.0, 1.0);
					cr.rectangle(handle_x - 2.0, handle_y - 2.0, 4.0, 4.0);
					cr.fill().ok();
				}
			}
		}
		Ok(())
	}

	fn toolbar_hover(
		width: f64,
		(mouse_x, mouse_y): (f64, f64),
		config: &SelectionConfig,
	) -> Option<usize> {
		let item_width = config.toolbar_item_width;
		let x = (width - item_width * Tool::all().len() as f64) / 2.0;
		if mouse_y < config.toolbar_y || mouse_y > config.toolbar_y + config.toolbar_height {
			return None;
		}
		(0..Tool::all().len()).find(|&index| {
			let left = x + index as f64 * item_width;
			mouse_x >= left && mouse_x < left + item_width
		})
	}

	fn draw_toolbar(
		cr: &Context,
		width: f64,
		active: Tool,
		hovered: Option<usize>,
		config: &SelectionConfig,
		cached_icons: &mut Option<ImageSurface>,
		scale: (f64, f64),
	) {
		let tools = Tool::all();

		let item_w = config.toolbar_item_width;
		let h = config.toolbar_height;
		let total_w = item_w * tools.len() as f64;
		let x = (width - total_w) / 2.0;
		let y = config.toolbar_y;

		graphics::set_source_color(cr, config.toolbar_background_color);
		cr.rectangle(x, y, total_w, h);
		cr.fill().ok();

		let mut hovered_tooltip = None;

		for (i, tool) in tools.iter().enumerate() {
			let tip = tool.behavior().tooltip();
			let tx = x + i as f64 * item_w;

			let is_hovered = hovered == Some(i);

			if *tool == active {
				graphics::set_source_color(cr, config.toolbar_active_color);
				cr.rectangle(tx, y, item_w, h);
				cr.fill().ok();
			} else if is_hovered {
				graphics::set_source_color(cr, config.toolbar_hover_color);
				cr.rectangle(tx, y, item_w, h);
				cr.fill().ok();
			}

			if is_hovered {
				hovered_tooltip = Some((tip, tx + (item_w / 2.0), y + h + 10.0));
			}
		}

		let icons_w = ((total_w * scale.0).ceil() as i32).max(1);
		let icons_h = ((h * scale.1).ceil() as i32).max(1);
		if cached_icons
			.as_ref()
			.is_none_or(|s| s.width() != icons_w || s.height() != icons_h)
			&& let Ok(surface) = ImageSurface::create(Format::ARgb32, icons_w, icons_h)
			&& let Ok(icon_cr) = Context::new(&surface)
		{
			icon_cr.scale(scale.0, scale.1);
			icon_cr.set_source_rgb(1.0, 1.0, 1.0);
			let layout = create_layout(&icon_cr);
			let font = pango::FontDescription::from_string("system-ui 18");
			layout.set_font_description(Some(&font));

			for (i, tool) in tools.iter().enumerate() {
				let icon = tool.behavior().icon();
				let tx = i as f64 * item_w;
				layout.set_text(icon);
				let (_, logical_rect) = layout.pixel_extents();
				let icon_w = logical_rect.width() as f64;
				let icon_h = logical_rect.height() as f64;
				icon_cr.move_to(tx + (item_w - icon_w) / 2.0, (h - icon_h) / 2.0);
				show_layout(&icon_cr, &layout);
			}
			surface.flush();
			*cached_icons = Some(surface);
		}

		if let Some(icons_surface) = cached_icons.as_ref()
			&& cr.save().is_ok()
		{
			cr.identity_matrix();
			if cr
				.set_source_surface(icons_surface, (x * scale.0).round(), (y * scale.1).round())
				.is_ok()
			{
				cr.paint().ok();
			}
			let _ = cr.restore();
		}

		if let Some((tip, t_x, t_y)) = hovered_tooltip {
			let layout = create_layout(cr);
			layout.set_text(tip);
			let font = pango::FontDescription::from_string("system-ui Bold 12");
			layout.set_font_description(Some(&font));

			let (_, logical_rect) = layout.pixel_extents();
			let text_w = logical_rect.width() as f64;
			let text_h = logical_rect.height() as f64;

			let padding_x = 16.0;
			let padding_y = 10.0;
			let tip_w = text_w + padding_x;
			let tip_h = text_h + padding_y;

			let adjusted_x = t_x - (tip_w / 2.0);

			cr.set_source_rgba(0.0, 0.0, 0.0, 0.9);
			cr.rectangle(adjusted_x, t_y, tip_w, tip_h);
			cr.fill().ok();

			cr.set_source_rgb(1.0, 1.0, 1.0);
			cr.move_to(
				adjusted_x + (tip_w - text_w) / 2.0,
				t_y + (tip_h - text_h) / 2.0,
			);
			show_layout(cr, &layout);
		}
	}
}

impl ProvidesRegistryState for AppState {
	fn registry(&mut self) -> &mut RegistryState {
		&mut self.registry_state
	}
	smithay_client_toolkit::registry_handlers!(AppState);
}

delegate_registry!(AppState);
delegate_compositor!(AppState);
delegate_shm!(AppState);
delegate_output!(AppState);
delegate_layer!(AppState);
delegate_seat!(AppState);
delegate_pointer!(AppState);
delegate_keyboard!(AppState);
wayland_client::delegate_noop!(AppState: ignore WpViewporter);
wayland_client::delegate_noop!(AppState: ignore WpViewport);

#[rustfmt::skip]
impl RegistryHandler<AppState> for AppState {
    fn new_global(_: &mut AppState,_: &Connection,_: &QueueHandle<Self>,_: u32,_: &str,_: u32,) {}
    fn remove_global(_: &mut AppState, _: &Connection, _: &QueueHandle<Self>, _: u32, _: &str) {}
}

impl OutputHandler for AppState {
	fn output_state(&mut self) -> &mut OutputState {
		&mut self.output_state
	}
	fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
	fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
	fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for AppState {
	fn shm_state(&mut self) -> &mut Shm {
		&mut self.shm_state
	}
}
#[rustfmt::skip]
impl LayerShellHandler for AppState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }
    fn configure(
        &mut self,_: &Connection,qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        _: smithay_client_toolkit::shell::wlr_layer::LayerSurfaceConfigure,_: u32,
    ) {
        if let Some(i) = self
            .surfaces
            .iter()
            .position(|s| &s.wl_surface == layer.wl_surface())
        {
            self.surfaces[i].configured = true;
            if self.surfaces[i].canvas_ready && !self.surfaces[i].waiting_for_frame {
                self.commit_surface(i, qh);
            }
        }
    }
}
#[rustfmt::skip]
impl SeatHandler for AppState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,_: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.seat_state
                .get_pointer(qh, &seat)
                .expect("failed to get pointer");
        }
        if capability == Capability::Keyboard {
            self.seat_state
                .get_keyboard(qh, &seat, None)
                .expect("failed to get keyboard");
        }
    }
    fn remove_capability(
        &mut self,_: &Connection,_: &QueueHandle<Self>,_: wl_seat::WlSeat,_: Capability,
    ) {
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

#[rustfmt::skip]
impl PointerHandler for AppState {
    fn pointer_frame(
        &mut self,_: &Connection,qh: &QueueHandle<Self>,pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut state = self.state.lock().unwrap();
        for event in events {
            if let PointerEventKind::Enter { serial, .. } = event.kind {
                if self.cursor_shape_device.is_none()
                    && let Some(ref mgr) = self.cursor_shape_manager {
                        self.cursor_shape_device = Some(mgr.get_shape_device(pointer, qh));
                    }
                if let Some(ref device) = self.cursor_shape_device {
                    device.set_shape(serial, Shape::Crosshair);
                }
            }

            if let PointerEventKind::Enter { .. } = event.kind &&
                let Some(sd) = self.surfaces.iter().find(|s| s.wl_surface == event.surface) {
                state.handle_pointer_enter(sd.dimensions.0 as f64, (
                    sd.output.logical_position.x as f64,
                    sd.output.logical_position.y as f64,
                ));
            }

            let global_pos = (
                event.position.0 + state.current_offset.0,
                event.position.1 + state.current_offset.1,
            );

            match event.kind {
                PointerEventKind::Press { button, .. } => {
                    state.handle_pointer_press(global_pos, event.position, button, self.modifiers.ctrl);
                }
                PointerEventKind::Release { button, .. } => {
                    state.handle_pointer_release(global_pos, button);
                }
                PointerEventKind::Motion { .. } => {
					let had_global_invalidation = state.dirty;
                    state.handle_pointer_motion(global_pos, self.modifiers.shift, self.modifiers.alt);
					let interaction_affects_multiple_surfaces = state.is_dragging
						|| state.is_moving_annotation
						|| state.annotation_resize_handle.is_some();
					if state.dirty
						&& !had_global_invalidation
						&& !interaction_affects_multiple_surfaces
					{
						if let Some(surface) = self.surfaces.iter_mut().find(|surface| {
							surface.wl_surface == event.surface
						}) {
							surface.redraw_pending = true;
							surface.canvas_ready = false;
						}
						state.dirty = false;
					}
                }
                _ => {}
            }
        }
    }
}
#[rustfmt::skip]
impl KeyboardHandler for AppState {
    fn press_key(
        &mut self,_: &Connection,_: &QueueHandle<Self>,_: &WlKeyboard,_: u32,
        event: KeyEvent,
    ) {
        let mut s = self.state.lock().unwrap();

        if let Some(idx) = s.editing_text_idx {
            match event.keysym {
                Keysym::Return
                | Keysym::Escape => {
                    s.editing_text_idx = None;
                }
                Keysym::BackSpace => {
                    if let Some(ref mut text) = s.annotations[idx].text {
                        text.pop();
                    }
                }
                _ => {
                    if let Some(ref txt) = event.utf8
                        && txt.chars().all(|c| !c.is_control())
                            && let Some(ref mut text) = s.annotations[idx].text {
                                text.push_str(txt);
                            }
                }
            }
            s.dirty = true;
            return;
        }

        match event.keysym {
            Keysym::Return => {
                if !s.config.multi_region_mode || !s.regions.is_empty() {
                    s.finished = true;
                }
            }
            Keysym::Escape => s.cancelled = true,
            Keysym::BackSpace => {
                if !s.annotations.is_empty() {
					let index = s.annotations.len() - 1;
					s.remove_annotation(index);
                    s.dirty = true;
                }
            }
            Keysym::Delete => {
				if let Some(idx) = s.selected_region {
					s.remove_region(idx);
					s.selected_region = None;
					s.region_interaction = None;
					s.original_region = None;
					s.dirty = true;
				} else if let Some(idx) = s.selected_annotation {
					s.remove_annotation(idx);
                    s.selected_annotation = None;
                    s.dirty = true;
                }
            }
            Keysym::z | Keysym::Z => {
                if self.modifiers.ctrl {
                    if self.modifiers.shift {
                        s.redo();
                    } else {
                        s.undo();
                    }
                }
            }
            Keysym::y | Keysym::Y => {
                if self.modifiers.ctrl {
                    s.redo();
                }
            }
            Keysym::d | Keysym::D if self.modifiers.ctrl => {
                s.duplicate_selected();
            }
            Keysym::bracketleft => {
                if self.modifiers.ctrl {
                    if self.modifiers.shift {
                        s.move_selected_to_back();
                    } else {
                        s.move_selected_down();
                    }
                }
            }
            Keysym::bracketright => {
                if self.modifiers.ctrl {
                    if self.modifiers.shift {
                        s.move_selected_to_front();
                    } else {
                        s.move_selected_up();
                    }
                }
            }
            _ => {
                if let Some(tool) = Tool::from_keysym(event.keysym) {
                    s.active_tool = tool;
                    s.selected_annotation = None;
					s.selected_region = None;
                    s.dirty = true;
                }
            }
        }
    }
    fn update_modifiers(&mut self,	_: &Connection,	_: &QueueHandle<Self>,	_: &WlKeyboard,	_: u32,	modifiers: Modifiers,	_: RawModifiers,	_: u32,) {
        self.modifiers = modifiers;
    }
    fn release_key(	&mut self,	_: &Connection,	_: &QueueHandle<Self>,	_: &WlKeyboard,	_: u32,	_: KeyEvent,) {}
    fn repeat_key(&mut self,_: &Connection,	_: &QueueHandle<Self>,	_: &wl_keyboard::WlKeyboard,	_: u32,	_: KeyEvent) {}
    fn enter(&mut self,	_: &Connection,	_: &QueueHandle<Self>,	_: &WlKeyboard,	_: &WlSurface,	_: u32,	_: &[u32],	_: &[Keysym]){}
    fn leave(&mut self,	_: &Connection,	_: &QueueHandle<Self>,	_: &WlKeyboard,	_: &WlSurface,	_: u32) {}
}

#[rustfmt::skip]
impl smithay_client_toolkit::compositor::CompositorHandler for AppState {
    fn scale_factor_changed(&mut self,_: &Connection,_: &QueueHandle<Self>,_: &wl_surface::WlSurface,_: i32,) {}
    fn surface_enter(&mut self,_: &Connection,_: &QueueHandle<Self>,_: &wl_surface::WlSurface,_: &wl_output::WlOutput,) {}
    fn surface_leave(&mut self,_: &Connection,_: &QueueHandle<Self>,_: &wl_surface::WlSurface,_: &wl_output::WlOutput,) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(sd) = self.surfaces.iter_mut().find(|s| &s.wl_surface == surface) {
            sd.waiting_for_frame = false;
        }
    }
    fn transform_changed(&mut self,_: &Connection,_: &QueueHandle<Self>,_: &WlSurface,_: wayland_client::protocol::wl_output::Transform) {}
}
