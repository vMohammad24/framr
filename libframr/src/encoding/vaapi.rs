use std::ffi::CString;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use ffmpeg::Rational;
use ffmpeg::filter;
use ffmpeg::format::Pixel;
use ffmpeg::util::frame::video::Video;
use ffmpeg_next as ffmpeg;

use super::CompositeOutput;
use super::converter::packed_format;
use super::vaapi_vpp::DirectVpp;
use crate::{DmaBuf, Frame, FrameData, PixelFormat, Transform};

pub(crate) struct VaapiFrames {
	device: *mut ffmpeg::ffi::AVBufferRef,
	frames: *mut ffmpeg::ffi::AVBufferRef,
	sources: Vec<DmaBufSource>,
	background: Option<Video>,
	direct: Option<DirectVpp>,
	graph: filter::Graph,
}

impl VaapiFrames {
	#[allow(clippy::too_many_arguments)]
	pub(crate) fn new(
		encoder: &mut ffmpeg::encoder::video::Video,
		device_path: Option<&Path>,
		software_format: Pixel,
		width: u32,
		height: u32,
		visible_width: u32,
		visible_height: u32,
		source_format: Pixel,
		source_width: u32,
		source_height: u32,
		fps: u32,
		dmabuf_input: bool,
	) -> Result<Self> {
		let device_path = crate::gpu::render_node(device_path)?;
		let mut result = Self::allocate(encoder, &device_path, software_format, width, height)?;
		if dmabuf_input {
			result.sources.push(DmaBufSource::new(
				result.device,
				&device_path,
				source_format,
				source_width,
				source_height,
			)?);
		}
		result.configure_vpp(
			source_format,
			source_width,
			source_height,
			software_format,
			width,
			height,
			visible_width,
			visible_height,
			fps,
			encoder.time_base(),
		)?;
		Ok(result)
	}

	pub(super) fn direct_composite(
		encoder: &mut ffmpeg::encoder::video::Video,
		device: Option<&Path>,
		width: u32,
		height: u32,
		tiles: &[CompositeOutput],
		inputs: &[(Frame, usize)],
	) -> Result<Self> {
		let device = crate::gpu::render_node(device)?;
		let mut result = Self::allocate(encoder, &device, Pixel::NV12, width, height)?;
		for (frame, _) in inputs {
			result.sources.push(DmaBufSource::new(
				result.device,
				&device,
				packed_format(frame),
				u32::try_from(frame.format.width)?,
				u32::try_from(frame.format.height)?,
			)?);
		}
		result.direct = Some(DirectVpp::new(result.device, width, height, tiles, inputs)?);
		Ok(result)
	}

	pub(super) fn composite(
		encoder: &mut ffmpeg::encoder::video::Video,
		device: Option<&Path>,
		width: u32,
		height: u32,
		fps: u32,
		tiles: &[CompositeOutput],
		inputs: &[(Frame, usize)],
	) -> Result<Self> {
		let device = crate::gpu::render_node(device)?;
		let mut result = Self::allocate(encoder, &device, Pixel::NV12, width, height)?;
		let covered_area: u64 = tiles
			.iter()
			.map(|tile| u64::from(tile.width) * u64::from(tile.height))
			.sum();
		let needs_background = covered_area != u64::from(width) * u64::from(height);
		let mut layout: Vec<_> = tiles
			.iter()
			.map(|tile| format!("{}_{}_{}x{}", tile.x, tile.y, tile.width, tile.height))
			.collect();
		if needs_background {
			layout.insert(0, format!("0_0_{width}x{height}"));
		}
		let mut stack = result.hardware_filter(
			"xstack_vaapi",
			"stack",
			&format!("inputs={}:layout={}", layout.len(), layout.join("|")),
		)?;
		let buffer =
			filter::find("buffer").ok_or_else(|| anyhow!("FFmpeg buffer filter is unavailable"))?;
		if needs_background {
			let mut background = result.graph.add(
				&buffer,
				"background",
				&format!(
					"video_size=16x16:pix_fmt=nv12:time_base=1/{fps}:pixel_aspect=1/1:range=full"
				),
			)?;
			let mut upload = result.hardware_filter("hwupload", "upload_background", "")?;
			background.link(0, &mut upload, 0);
			upload.link(0, &mut stack, 0);
			let mut black = Video::new(Pixel::NV12, 16, 16);
			black.set_color_range(ffmpeg::color::Range::JPEG);
			black.data_mut(0).fill(0);
			black.data_mut(1).fill(128);
			result.background = Some(black);
		}
		for (index, (frame, _)) in inputs.iter().enumerate() {
			let source_width = u32::try_from(frame.format.width)?;
			let source_height = u32::try_from(frame.format.height)?;
			let format = packed_format(frame);
			let format_name = format
				.descriptor()
				.ok_or_else(|| anyhow!("unsupported VAAPI source pixel format"))?
				.name();
			let source =
				DmaBufSource::new(result.device, &device, format, source_width, source_height)?;
			let mut input = result.graph.add(
				&buffer,
				&format!("input{index}"),
				&format!(
					"video_size={source_width}x{source_height}:pix_fmt={format_name}:time_base=1/{fps}:pixel_aspect=1/1"
				),
			)?;
			source.set_parameters(
				&mut input,
				source_width,
				source_height,
				fps,
				Rational(1, fps as i32),
			)?;
			let mut converted =
				result.hardware_filter("scale_vaapi", &format!("format{index}"), "format=nv12")?;
			input.link(0, &mut converted, 0);
			let mut previous = converted;
			if let Some(direction) = transpose_direction(frame.transform) {
				let mut filter = result.hardware_filter(
					"transpose_vaapi",
					&format!("rotate{index}"),
					&format!("dir={direction}"),
				)?;
				previous.link(0, &mut filter, 0);
				previous = filter;
			}
			previous.link(
				0,
				&mut stack,
				u32::try_from(index)? + u32::from(needs_background),
			);
			result.sources.push(source);
		}
		let sink = filter::find("buffersink")
			.ok_or_else(|| anyhow!("FFmpeg buffersink filter is unavailable"))?;
		let mut output = result.graph.add(&sink, "out", "")?;
		stack.link(0, &mut output, 0);
		result.graph.validate()?;
		Ok(result)
	}

	pub(super) fn process_composite(
		&mut self,
		frames: &[(Frame, usize)],
		pts: i64,
	) -> Result<Video> {
		if let Some(direct) = &self.direct {
			let inputs = frames
				.iter()
				.zip(&self.sources)
				.map(|((frame, _), source)| source.import(frame, pts))
				.collect::<Result<Vec<_>>>()?;
			return direct.render(self.frames, &inputs);
		}
		if let Some(black) = &mut self.background {
			black.set_pts(Some(pts));
			self.graph
				.get("background")
				.ok_or_else(|| anyhow!("VAAPI composition background disappeared"))?
				.source()
				.add(black)?;
		}
		for (index, ((frame, _), source)) in frames.iter().zip(&self.sources).enumerate() {
			let video = source.import(frame, pts)?;
			self.graph
				.get(&format!("input{index}"))
				.ok_or_else(|| anyhow!("VAAPI composition input disappeared"))?
				.source()
				.add(&video)?;
		}
		self.read_output()
	}

	fn hardware_filter(&mut self, kind: &str, name: &str, args: &str) -> Result<filter::Context> {
		let filter =
			filter::find(kind).ok_or_else(|| anyhow!("FFmpeg {kind} filter is unavailable"))?;
		self.add_hardware_filter(&filter, name, args)
	}

	fn allocate(
		encoder: &mut ffmpeg::encoder::video::Video,
		device_path: &Path,
		software_format: Pixel,
		width: u32,
		height: u32,
	) -> Result<Self> {
		let device_name = CString::new(device_path.as_os_str().as_encoded_bytes())?;
		let mut device = ptr::null_mut();
		let create_result = unsafe {
			ffmpeg::ffi::av_hwdevice_ctx_create(
				&mut device,
				ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
				device_name.as_ptr(),
				ptr::null_mut(),
				0,
			)
		};
		if create_result < 0 {
			return Err(anyhow!(
				"failed to open VAAPI device {}: {}",
				device_path.display(),
				ffmpeg::Error::from(create_result)
			));
		}
		let frames = unsafe { ffmpeg::ffi::av_hwframe_ctx_alloc(device) };
		if frames.is_null() {
			unsafe { ffmpeg::ffi::av_buffer_unref(&mut device) };
			return Err(anyhow!("failed to allocate VAAPI frame context"));
		}
		unsafe {
			let context = (*frames).data.cast::<ffmpeg::ffi::AVHWFramesContext>();
			(*context).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
			(*context).sw_format = software_format.into();
			(*context).width = width as i32;
			(*context).height = height as i32;
			(*context).initial_pool_size = 8;
		}
		let init_result = unsafe { ffmpeg::ffi::av_hwframe_ctx_init(frames) };
		if init_result < 0 {
			let mut frames = frames;
			unsafe {
				ffmpeg::ffi::av_buffer_unref(&mut frames);
				ffmpeg::ffi::av_buffer_unref(&mut device);
			}
			return Err(anyhow!(
				"failed to initialize VAAPI frames: {}",
				ffmpeg::Error::from(init_result)
			));
		}
		unsafe {
			ffmpeg::ffi::av_buffer_unref(&mut (*encoder.as_mut_ptr()).hw_frames_ctx);
			(*encoder.as_mut_ptr()).hw_frames_ctx = ffmpeg::ffi::av_buffer_ref(frames);
		}
		Ok(Self {
			device,
			frames,
			sources: Vec::new(),
			background: None,
			direct: None,
			graph: filter::Graph::new(),
		})
	}

	#[allow(clippy::too_many_arguments)]
	fn configure_vpp(
		&mut self,
		source_format: Pixel,
		source_width: u32,
		source_height: u32,
		output_format: Pixel,
		output_width: u32,
		output_height: u32,
		visible_width: u32,
		visible_height: u32,
		fps: u32,
		time_base: Rational,
	) -> Result<()> {
		let input_filter =
			filter::find("buffer").ok_or_else(|| anyhow!("FFmpeg buffer filter is unavailable"))?;
		let upload_filter = filter::find("hwupload")
			.ok_or_else(|| anyhow!("FFmpeg hwupload filter is unavailable"))?;
		let scale_filter = filter::find("scale_vaapi")
			.ok_or_else(|| anyhow!("FFmpeg scale_vaapi filter is unavailable"))?;
		let output_filter = filter::find("buffersink")
			.ok_or_else(|| anyhow!("FFmpeg buffersink filter is unavailable"))?;
		let source_name = source_format
			.descriptor()
			.ok_or_else(|| anyhow!("unsupported VAAPI source pixel format"))?
			.name();
		let output_name = output_format
			.descriptor()
			.ok_or_else(|| anyhow!("unsupported VAAPI output pixel format"))?
			.name();
		let input_args = format!(
			"video_size={source_width}x{source_height}:pix_fmt={source_name}:time_base={time_base}:pixel_aspect=1/1"
		);
		let scale_args = format!(
			"w={visible_width}:h={visible_height}:format={}",
			output_name
		);
		let mut input = self.graph.add(&input_filter, "in", &input_args)?;
		let mut scale = self.add_hardware_filter(&scale_filter, "scale", &scale_args)?;
		let mut output = self.graph.add(&output_filter, "out", "")?;
		if let Some(source) = self.sources.first() {
			source.set_parameters(&mut input, source_width, source_height, fps, time_base)?;
			input.link(0, &mut scale, 0);
		} else {
			let mut upload = self.add_hardware_filter(&upload_filter, "upload", "")?;
			input.link(0, &mut upload, 0);
			upload.link(0, &mut scale, 0);
		}
		if output_width != visible_width || output_height != visible_height {
			let pad_filter = filter::find("pad_vaapi")
				.ok_or_else(|| anyhow!("FFmpeg VAAPI padding filter is unavailable"))?;
			let pad_args = format!("w={output_width}:h={output_height}:x=0:y=0:color=black");
			let mut pad = self.add_hardware_filter(&pad_filter, "pad", &pad_args)?;
			scale.link(0, &mut pad, 0);
			pad.link(0, &mut output, 0);
		} else {
			scale.link(0, &mut output, 0);
		}
		self.graph.validate()?;
		Ok(())
	}

	fn add_hardware_filter(
		&mut self,
		filter: &filter::Filter,
		name: &str,
		args: &str,
	) -> Result<filter::Context> {
		let name = CString::new(name)?;
		let args = CString::new(args)?;
		let context = unsafe {
			ffmpeg::ffi::avfilter_graph_alloc_filter(
				self.graph.as_mut_ptr(),
				filter.as_ptr(),
				name.as_ptr(),
			)
		};
		if context.is_null() {
			return Err(anyhow!("failed to allocate VAAPI video filter"));
		}
		let device = unsafe { ffmpeg::ffi::av_buffer_ref(self.device) };
		if device.is_null() {
			return Err(anyhow!(
				"failed to reference VAAPI device for video processing"
			));
		}
		unsafe {
			(*context).hw_device_ctx = device;
		}
		let result = unsafe { ffmpeg::ffi::avfilter_init_str(context, args.as_ptr()) };
		if result < 0 {
			return Err(ffmpeg::Error::from(result).into());
		}
		Ok(unsafe { filter::Context::wrap(context) })
	}

	pub(crate) fn uses_dmabuf(&self) -> bool {
		!self.sources.is_empty()
	}

	pub(crate) fn import_dmabuf(&self, frame: &Frame, pts: i64) -> Result<Video> {
		self.sources
			.first()
			.ok_or_else(|| anyhow!("VAAPI DMA-BUF source is unavailable"))?
			.import(frame, pts)
	}

	pub(crate) fn process(&mut self, source: &Video) -> Result<Video> {
		self.graph
			.get("in")
			.ok_or_else(|| anyhow!("VAAPI input filter disappeared"))?
			.source()
			.add(source)?;
		self.read_output()
	}

	fn read_output(&mut self) -> Result<Video> {
		let mut output = Video::empty();
		self.graph
			.get("out")
			.ok_or_else(|| anyhow!("VAAPI output filter disappeared"))?
			.sink()
			.frame(&mut output)?;
		Ok(output)
	}
}

impl Drop for VaapiFrames {
	fn drop(&mut self) {
		self.direct.take();
		unsafe {
			ffmpeg::ffi::av_buffer_unref(&mut self.frames);
			ffmpeg::ffi::av_buffer_unref(&mut self.device);
		}
	}
}

struct DmaBufSource {
	drm_device: *mut ffmpeg::ffi::AVBufferRef,
	drm_frames: *mut ffmpeg::ffi::AVBufferRef,
	vaapi_source_frames: *mut ffmpeg::ffi::AVBufferRef,
}

impl DmaBufSource {
	fn new(
		device: *mut ffmpeg::ffi::AVBufferRef,
		device_path: &Path,
		source_format: Pixel,
		width: u32,
		height: u32,
	) -> Result<Self> {
		let mut source = Self {
			drm_device: ptr::null_mut(),
			drm_frames: ptr::null_mut(),
			vaapi_source_frames: ptr::null_mut(),
		};
		let device_name = CString::new(device_path.as_os_str().as_encoded_bytes())?;
		let result = unsafe {
			ffmpeg::ffi::av_hwdevice_ctx_create(
				&mut source.drm_device,
				ffmpeg::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
				device_name.as_ptr(),
				ptr::null_mut(),
				0,
			)
		};
		if result < 0 {
			return Err(anyhow!(
				"failed to create DRM device for DMA-BUF import: {}",
				ffmpeg::Error::from(result)
			));
		}
		source.drm_frames = unsafe { ffmpeg::ffi::av_hwframe_ctx_alloc(source.drm_device) };
		if source.drm_frames.is_null() {
			return Err(anyhow!("failed to allocate DRM frame context"));
		}
		unsafe {
			let context = (*source.drm_frames)
				.data
				.cast::<ffmpeg::ffi::AVHWFramesContext>();
			(*context).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
			(*context).sw_format = source_format.into();
			(*context).width = width as i32;
			(*context).height = height as i32;
		}
		let result = unsafe { ffmpeg::ffi::av_hwframe_ctx_init(source.drm_frames) };
		if result < 0 {
			return Err(anyhow!(
				"failed to initialize DRM frame context: {}",
				ffmpeg::Error::from(result)
			));
		}
		let result = unsafe {
			ffmpeg::ffi::av_hwframe_ctx_create_derived(
				&mut source.vaapi_source_frames,
				ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
				device,
				source.drm_frames,
				ffmpeg::ffi::AV_HWFRAME_MAP_READ as i32,
			)
		};
		if result < 0 {
			return Err(anyhow!(
				"failed to derive VAAPI frames from DMA-BUF: {}",
				ffmpeg::Error::from(result)
			));
		}
		Ok(source)
	}

	fn set_parameters(
		&self,
		input: &mut filter::Context,
		width: u32,
		height: u32,
		fps: u32,
		time_base: Rational,
	) -> Result<()> {
		let parameters = unsafe { ffmpeg::ffi::av_buffersrc_parameters_alloc() };
		if parameters.is_null() {
			return Err(anyhow!("failed to allocate DMA-BUF filter parameters"));
		}
		unsafe {
			(*parameters).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
			(*parameters).color_range = ffmpeg::ffi::AVColorRange::AVCOL_RANGE_JPEG;
			(*parameters).time_base = time_base.into();
			(*parameters).width = width as i32;
			(*parameters).height = height as i32;
			(*parameters).sample_aspect_ratio = ffmpeg::ffi::AVRational { num: 1, den: 1 };
			(*parameters).frame_rate = ffmpeg::ffi::AVRational {
				num: fps as i32,
				den: 1,
			};
			(*parameters).hw_frames_ctx = ffmpeg::ffi::av_buffer_ref(self.vaapi_source_frames);
		}
		let result =
			unsafe { ffmpeg::ffi::av_buffersrc_parameters_set(input.as_mut_ptr(), parameters) };
		unsafe {
			ffmpeg::ffi::av_buffer_unref(&mut (*parameters).hw_frames_ctx);
			ffmpeg::ffi::av_free(parameters.cast());
		}
		if result < 0 {
			return Err(ffmpeg::Error::from(result).into());
		}
		Ok(())
	}

	fn import(&self, frame: &Frame, pts: i64) -> Result<Video> {
		let FrameData::DmaBuf(dmabuf) = &frame.data else {
			return Err(anyhow!("VAAPI DMA-BUF input received a memory frame"));
		};
		if dmabuf.planes.is_empty() || dmabuf.planes.len() > 4 {
			return Err(anyhow!("unsupported DMA-BUF plane count"));
		}
		let height = usize::try_from(frame.format.height)?;
		let object_sizes = dmabuf
			.planes
			.iter()
			.map(|plane| {
				(plane.offset as usize)
					.checked_add(
						(plane.stride as usize)
							.checked_mul(height)
							.ok_or_else(|| anyhow!("DMA-BUF plane is too large"))?,
					)
					.ok_or_else(|| anyhow!("DMA-BUF plane is too large"))
			})
			.collect::<Result<Vec<_>>>()?;
		let descriptor = unsafe {
			ffmpeg::ffi::av_mallocz(std::mem::size_of::<ffmpeg::ffi::AVDRMFrameDescriptor>())
				.cast::<ffmpeg::ffi::AVDRMFrameDescriptor>()
		};
		if descriptor.is_null() {
			return Err(anyhow!("failed to allocate DRM frame descriptor"));
		}
		unsafe {
			(*descriptor).nb_objects = dmabuf.planes.len() as i32;
			(*descriptor).nb_layers = 1;
			(*descriptor).layers[0].format = drm_format(frame.format.format);
			(*descriptor).layers[0].nb_planes = dmabuf.planes.len() as i32;
			for (index, plane) in dmabuf.planes.iter().enumerate() {
				(*descriptor).objects[index].fd = plane.fd.as_raw_fd();
				(*descriptor).objects[index].size = object_sizes[index];
				(*descriptor).objects[index].format_modifier = dmabuf.modifier;
				(*descriptor).layers[0].planes[index].object_index = index as i32;
				(*descriptor).layers[0].planes[index].offset = plane.offset as isize;
				(*descriptor).layers[0].planes[index].pitch = plane.stride as isize;
			}
		}
		let owner = Arc::into_raw(dmabuf.clone()).cast_mut();
		let buffer = unsafe {
			ffmpeg::ffi::av_buffer_create(
				descriptor.cast(),
				std::mem::size_of::<ffmpeg::ffi::AVDRMFrameDescriptor>(),
				Some(free_drm_frame),
				owner.cast(),
				0,
			)
		};
		if buffer.is_null() {
			unsafe { free_drm_frame(owner.cast(), descriptor.cast()) };
			return Err(anyhow!("failed to reference DRM frame descriptor"));
		}
		let mut drm_frame = Video::empty();
		unsafe {
			let raw = drm_frame.as_mut_ptr();
			(*raw).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
			(*raw).width = frame.format.width;
			(*raw).height = frame.format.height;
			(*raw).pts = pts;
			(*raw).data[0] = descriptor.cast();
			(*raw).buf[0] = buffer;
			(*raw).hw_frames_ctx = ffmpeg::ffi::av_buffer_ref(self.drm_frames);
		}
		let mut vaapi_frame = Video::empty();
		unsafe {
			let raw = vaapi_frame.as_mut_ptr();
			(*raw).format = ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
			(*raw).hw_frames_ctx = ffmpeg::ffi::av_buffer_ref(self.vaapi_source_frames);
		}
		let result = unsafe {
			ffmpeg::ffi::av_hwframe_map(
				vaapi_frame.as_mut_ptr(),
				drm_frame.as_ptr(),
				ffmpeg::ffi::AV_HWFRAME_MAP_READ as i32,
			)
		};
		if result < 0 {
			return Err(anyhow!(
				"failed to import DMA-BUF into VAAPI: {}",
				ffmpeg::Error::from(result)
			));
		}
		vaapi_frame.set_pts(Some(pts));
		vaapi_frame.set_color_range(ffmpeg::color::Range::JPEG);
		Ok(vaapi_frame)
	}
}

impl Drop for DmaBufSource {
	fn drop(&mut self) {
		unsafe {
			ffmpeg::ffi::av_buffer_unref(&mut self.vaapi_source_frames);
			ffmpeg::ffi::av_buffer_unref(&mut self.drm_frames);
			ffmpeg::ffi::av_buffer_unref(&mut self.drm_device);
		}
	}
}

fn transpose_direction(transform: Transform) -> Option<&'static str> {
	Some(match transform {
		Transform::Normal => return None,
		Transform::_90 => "clock",
		Transform::_180 => "reversal",
		Transform::_270 => "cclock",
		Transform::Flipped => "hflip",
		Transform::Flipped90 => "clock_flip",
		Transform::Flipped180 => "vflip",
		Transform::Flipped270 => "cclock_flip",
	})
}

fn drm_format(format: PixelFormat) -> u32 {
	use drm_fourcc::DrmFourcc;
	match format {
		PixelFormat::Argb8888 => DrmFourcc::Argb8888 as u32,
		PixelFormat::Xrgb8888 => DrmFourcc::Xrgb8888 as u32,
		PixelFormat::Abgr8888 => DrmFourcc::Abgr8888 as u32,
		PixelFormat::Xbgr8888 => DrmFourcc::Xbgr8888 as u32,
		PixelFormat::Abgr2101010 => DrmFourcc::Abgr2101010 as u32,
		PixelFormat::Xbgr2101010 => DrmFourcc::Xbgr2101010 as u32,
	}
}

unsafe extern "C" fn free_drm_frame(owner: *mut libc::c_void, descriptor: *mut u8) {
	unsafe {
		ffmpeg::ffi::av_free(descriptor.cast());
		drop(Arc::from_raw(owner.cast::<DmaBuf>()));
	}
}
