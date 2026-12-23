use std::ffi::CStr;
use std::ptr;

use anyhow::{Result, anyhow, bail};
use ffmpeg::ffi::{self, AVBufferRef, AVHWDeviceContext, AVHWFramesContext};
use ffmpeg::format::Pixel;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use super::CompositeOutput;
use crate::{Frame, Transform};

#[allow(
	dead_code,
	non_camel_case_types,
	non_snake_case,
	non_upper_case_globals
)]
mod va {
	include!(concat!(env!("OUT_DIR"), "/vaapi.rs"));
}

pub(super) struct DirectVpp {
	display: va::VADisplay,
	config: va::VAConfigID,
	context: va::VAContextID,
	background: Option<Video>,
	layers: Vec<Layer>,
}

struct Layer {
	source: va::VARectangle,
	destination: va::VARectangle,
	rotation: u32,
	mirror: u32,
}

impl DirectVpp {
	pub(super) fn new(
		device: *mut AVBufferRef,
		width: u32,
		height: u32,
		tiles: &[CompositeOutput],
		inputs: &[(Frame, usize)],
	) -> Result<Self> {
		if tiles.len() != inputs.len() || tiles.is_empty() {
			bail!("missing VAAPI composition inputs");
		}
		let display = unsafe {
			let context = (*device).data.cast::<AVHWDeviceContext>();
			(*(*context).hwctx.cast::<ffi::AVVAAPIDeviceContext>()).display
		};
		if display.is_null() {
			bail!("VAAPI compositor has no display");
		}
		let mut result = Self {
			display,
			config: va::VA_INVALID_ID,
			context: va::VA_INVALID_ID,
			background: None,
			layers: Vec::with_capacity(inputs.len() + 1),
		};
		check(
			unsafe {
				va::vaCreateConfig(
					display,
					va::VAProfileNone,
					va::VAEntrypointVideoProc,
					ptr::null_mut(),
					0,
					&mut result.config,
				)
			},
			"create VAAPI video processing configuration",
		)?;
		let (w, h) = (i32::try_from(width)?, i32::try_from(height)?);
		check(
			unsafe {
				va::vaCreateContext(
					display,
					result.config,
					w,
					h,
					va::VA_PROGRESSIVE as i32,
					ptr::null_mut(),
					0,
					&mut result.context,
				)
			},
			"create VAAPI composition context",
		)?;
		let mut caps: va::VAProcPipelineCaps = unsafe { std::mem::zeroed() };
		check(
			unsafe {
				va::vaQueryVideoProcPipelineCaps(
					display,
					result.context,
					ptr::null_mut(),
					0,
					&mut caps,
				)
			},
			"query VAAPI composition capabilities",
		)?;

		let covered_area: u64 = tiles
			.iter()
			.map(|tile| u64::from(tile.width) * u64::from(tile.height))
			.sum();
		if covered_area != u64::from(width) * u64::from(height) {
			result.background = Some(black_frame(device)?);
			result.layers.push(Layer::new(
				rectangle(0, 0, 16, 16)?,
				rectangle(0, 0, width, height)?,
				Transform::Normal,
			));
		}
		for (tile, (frame, _)) in tiles.iter().zip(inputs) {
			let layer = Layer::new(
				rectangle(
					0,
					0,
					u32::try_from(frame.format.width)?,
					u32::try_from(frame.format.height)?,
				)?,
				rectangle(tile.x, tile.y, tile.width, tile.height)?,
				frame.transform,
			);
			if (layer.rotation != va::VA_ROTATION_NONE
				&& caps.rotation_flags & (1 << layer.rotation) == 0)
				|| caps.mirror_flags & layer.mirror != layer.mirror
			{
				bail!("VAAPI driver does not support the requested output transform");
			}
			result.layers.push(layer);
		}

		Ok(result)
	}

	pub(super) fn render(&self, pool: *mut AVBufferRef, inputs: &[Video]) -> Result<Video> {
		let output = video_frame(pool)?;
		let sources = self.background.iter().chain(inputs);
		let mut buffers = Vec::with_capacity(self.layers.len());
		let target = surface(&output);
		let prepare = (|| -> Result<()> {
			for (index, (source, layer)) in sources.zip(&self.layers).enumerate() {
				let mut params: va::VAProcPipelineParameterBuffer = unsafe { std::mem::zeroed() };
				params.surface = surface(source);
				params.surface_region = &layer.source;
				params.output_region = &layer.destination;
				params.rotation_state = layer.rotation;
				params.mirror_state = layer.mirror;
				params.surface_color_standard = va::VAProcColorStandardExplicit;
				params.output_color_standard = va::VAProcColorStandardExplicit;
				params.input_color_properties.color_range = va::VA_SOURCE_RANGE_FULL as u8;
				params.input_color_properties.colour_primaries =
					ffi::AVColorPrimaries::AVCOL_PRI_UNSPECIFIED as u8;
				params.input_color_properties.transfer_characteristics =
					ffi::AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED as u8;
				params.input_color_properties.matrix_coefficients =
					if index == 0 && self.background.is_some() {
						ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED as u8
					} else {
						ffi::AVColorSpace::AVCOL_SPC_RGB as u8
					};
				params.output_color_properties = params.input_color_properties;
				params.output_color_properties.matrix_coefficients =
					ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED as u8;
				let mut buffer = va::VA_INVALID_ID;
				check(
					unsafe {
						va::vaCreateBuffer(
							self.display,
							self.context,
							va::VAProcPipelineParameterBufferType,
							size_of::<va::VAProcPipelineParameterBuffer>() as u32,
							1,
							ptr::from_mut(&mut params).cast(),
							&mut buffer,
						)
					},
					"create VAAPI composition parameters",
				)?;
				buffers.push(buffer);
			}
			check(
				unsafe { va::vaBeginPicture(self.display, self.context, target) },
				"begin VAAPI composition",
			)?;
			let rendered = buffers.iter_mut().try_for_each(|buffer| {
				check(
					unsafe { va::vaRenderPicture(self.display, self.context, buffer, 1) },
					"submit VAAPI composition layer",
				)
			});
			let ended = check(
				unsafe { va::vaEndPicture(self.display, self.context) },
				"finish VAAPI composition",
			);
			let synced = check(
				unsafe { va::vaSyncSurface(self.display, target) },
				"synchronize VAAPI composition target",
			);
			rendered.and(ended).and(synced)
		})();
		for buffer in buffers {
			unsafe { va::vaDestroyBuffer(self.display, buffer) };
		}
		prepare?;
		Ok(output)
	}
}

impl Drop for DirectVpp {
	fn drop(&mut self) {
		unsafe {
			if self.context != va::VA_INVALID_ID {
				va::vaDestroyContext(self.display, self.context);
			}
			if self.config != va::VA_INVALID_ID {
				va::vaDestroyConfig(self.display, self.config);
			}
		}
	}
}

impl Layer {
	fn new(source: va::VARectangle, destination: va::VARectangle, transform: Transform) -> Self {
		let (rotation, mirror) = match transform {
			Transform::Normal => (va::VA_ROTATION_NONE, va::VA_MIRROR_NONE),
			Transform::_90 => (va::VA_ROTATION_90, va::VA_MIRROR_NONE),
			Transform::_180 => (va::VA_ROTATION_180, va::VA_MIRROR_NONE),
			Transform::_270 => (va::VA_ROTATION_270, va::VA_MIRROR_NONE),
			Transform::Flipped => (va::VA_ROTATION_NONE, va::VA_MIRROR_HORIZONTAL),
			Transform::Flipped90 => (va::VA_ROTATION_90, va::VA_MIRROR_VERTICAL),
			Transform::Flipped180 => (va::VA_ROTATION_NONE, va::VA_MIRROR_VERTICAL),
			Transform::Flipped270 => (va::VA_ROTATION_270, va::VA_MIRROR_VERTICAL),
		};
		Self {
			source,
			destination,
			rotation,
			mirror,
		}
	}
}

fn rectangle(x: i64, y: i64, width: u32, height: u32) -> Result<va::VARectangle> {
	Ok(va::VARectangle {
		x: i16::try_from(x)?,
		y: i16::try_from(y)?,
		width: u16::try_from(width)?,
		height: u16::try_from(height)?,
	})
}

fn surface(frame: &Video) -> va::VASurfaceID {
	unsafe { (*frame.as_ptr()).data[3] as usize as va::VASurfaceID }
}

fn video_frame(pool: *mut AVBufferRef) -> Result<Video> {
	let mut frame = Video::empty();
	let status = unsafe { ffi::av_hwframe_get_buffer(pool, frame.as_mut_ptr(), 0) };
	if status < 0 {
		return Err(ffmpeg::Error::from(status).into());
	}
	frame.set_color_range(ffmpeg::color::Range::JPEG);
	Ok(frame)
}

fn black_frame(device: *mut AVBufferRef) -> Result<Video> {
	let mut buffer = unsafe { ffi::av_hwframe_ctx_alloc(device) };
	if buffer.is_null() {
		bail!("failed to allocate VAAPI background frame context");
	}
	let result = (|| -> Result<Video> {
		unsafe {
			let context = (*buffer).data.cast::<AVHWFramesContext>();
			(*context).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
			(*context).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
			(*context).width = 16;
			(*context).height = 16;
		}
		let status = unsafe { ffi::av_hwframe_ctx_init(buffer) };
		if status < 0 {
			return Err(ffmpeg::Error::from(status).into());
		}
		let mut black = Video::new(Pixel::NV12, 16, 16);
		black.data_mut(0).fill(0);
		black.data_mut(1).fill(128);
		let mut hardware = video_frame(buffer)?;
		let status =
			unsafe { ffi::av_hwframe_transfer_data(hardware.as_mut_ptr(), black.as_ptr(), 0) };
		if status < 0 {
			return Err(ffmpeg::Error::from(status).into());
		}
		Ok(hardware)
	})();
	unsafe { ffi::av_buffer_unref(&mut buffer) };
	result
}

fn check(status: va::VAStatus, action: &str) -> Result<()> {
	if status as u32 == va::VA_STATUS_SUCCESS {
		return Ok(());
	}
	let description = unsafe { CStr::from_ptr(va::vaErrorStr(status)) }.to_string_lossy();
	Err(anyhow!("{action}: {description}"))
}
