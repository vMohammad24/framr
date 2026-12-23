use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use image::{ImageBuffer, Rgba, RgbaImage};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::{EventQueue, backend::WaylandError};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;

use crate::RecordingConfig;
use crate::backend::wlr::core::WlrBackend;
use crate::backend::wlr::dispatch::{CaptureState, FrameState, MultiCaptureState};
use crate::backend::wlr::dmabuf::DmaBufPool;
use crate::backend::wlr::shm::{
	ShmPool, ShmPoolError, WlBufferGuard, WlFrameGuard, allocate_shm_buffer, pixel_format_to_wl_shm,
};
use crate::backend::{CaptureBackend, RecordingHandle};
use crate::convert::{CapturePixelOrder, convert_to_bgra, convert_to_rgba};
use crate::encoding::FrameMessage;
use crate::error::FramrError;
use crate::output::{BgraImage, FrameFormat, LogicalRegion, OutputInfo};
use crate::transform::apply_transform;
use crate::{Frame, FrameData};

fn select_recording_device(mut config: RecordingConfig) -> Result<RecordingConfig> {
	if matches!(
		config.backend,
		crate::EncoderBackend::Vaapi | crate::EncoderBackend::Auto
	) {
		match crate::gpu::render_node(config.vaapi_device.as_deref()) {
			Ok(path) => config.vaapi_device = Some(path),
			Err(error) if config.backend == crate::EncoderBackend::Vaapi => return Err(error),
			Err(_) => config.vaapi_device = None,
		}
	}
	Ok(config)
}

impl CaptureBackend for WlrBackend {
	fn get_outputs(&self) -> Result<Vec<OutputInfo>> {
		Ok(self.outputs.clone())
	}

	fn capture_output(
		&self,
		output: &OutputInfo,
		region: Option<LogicalRegion>,
		include_cursor: bool,
	) -> Result<RgbaImage> {
		let wl_output = self
			.wl_outputs
			.get(output.id)
			.ok_or_else(|| anyhow::anyhow!("WlOutput not found for id {}", output.id))?;

		let region_raw = region.map(|r| {
			(
				r.position.x - output.logical_position.x,
				r.position.y - output.logical_position.y,
				r.size.width as i32,
				r.size.height as i32,
			)
		});

		let hw_size = (
			output.physical_size.width as i32,
			output.physical_size.height as i32,
		);
		let frame = self.capture_output_raw(
			wl_output,
			output.transform,
			hw_size,
			region_raw,
			include_cursor,
		)?;

		let frame_format = frame.format;
		let frame_transform = frame.transform;
		let stride = frame_format.stride as usize;
		let row_size = frame_format.width as usize * frame_format.format.bytes_per_pixel();
		let height = frame_format.height as usize;

		let mut raw = {
			let bytes = frame.bytes()?;
			let slice = bytes.as_ref();
			if stride == row_size {
				slice[..row_size * height].to_vec()
			} else {
				let mut packed = Vec::with_capacity(row_size * height);
				for row in slice.chunks_exact(stride).take(height) {
					packed.extend_from_slice(&row[..row_size]);
				}
				packed
			}
		};
		drop(frame);

		convert_to_rgba(&mut raw, frame_format.format)
			.ok_or_else(|| anyhow::anyhow!("unsupported pixel format"))?;

		let width = frame_format.width as u32;
		let height = frame_format.height as u32;

		let image = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, raw)
			.ok_or_else(|| anyhow::anyhow!("failed to create image buffer"))?;

		Ok(apply_transform(image, frame_transform))
	}

	fn capture_each_output_bgra(
		&self,
		include_cursor: bool,
	) -> Result<Vec<(OutputInfo, BgraImage)>> {
		let captured = self.capture_all_outputs_raw(include_cursor, CapturePixelOrder::Bgra)?;
		Ok(captured
			.into_iter()
			.map(|(output, img)| (output, BgraImage(img)))
			.collect())
	}

	fn capture_all_outputs(&self, include_cursor: bool) -> Result<RgbaImage> {
		let outputs = &self.outputs;
		let bounds = crate::output::bounding_region(outputs)
			.ok_or::<anyhow::Error>(FramrError::NoOutputs.into())?;

		let captured = self.capture_all_outputs_raw(include_cursor, CapturePixelOrder::Rgba)?;

		let mut scale_x = 1.0_f64;
		let mut scale_y = 1.0_f64;
		for (output, image) in &captured {
			scale_x = scale_x.max(image.width() as f64 / output.logical_size.width.max(1) as f64);
			scale_y = scale_y.max(image.height() as f64 / output.logical_size.height.max(1) as f64);
		}

		let total_width = (bounds.size.width as f64 * scale_x).round() as u32;
		let total_height = (bounds.size.height as f64 * scale_y).round() as u32;
		let mut composite = RgbaImage::new(total_width.max(1), total_height.max(1));

		for (output, image) in captured {
			let x0 =
				((output.logical_position.x - bounds.position.x) as f64 * scale_x).round() as i64;
			let y0 =
				((output.logical_position.y - bounds.position.y) as f64 * scale_y).round() as i64;
			let x1 = ((output.logical_position.x as i64 + output.logical_size.width as i64
				- bounds.position.x as i64) as f64
				* scale_x)
				.round() as i64;
			let y1 = ((output.logical_position.y as i64 + output.logical_size.height as i64
				- bounds.position.y as i64) as f64
				* scale_y)
				.round() as i64;
			let w = (x1 - x0).max(1) as u32;
			let h = (y1 - y0).max(1) as u32;

			let image = if image.width() != w || image.height() != h {
				image::imageops::resize(&image, w, h, image::imageops::FilterType::Triangle)
			} else {
				image
			};
			image::imageops::replace(&mut composite, &image, x0, y0);
		}

		Ok(composite)
	}

	fn start_recording(
		&self,
		output: &OutputInfo,
		region: Option<LogicalRegion>,
		include_cursor: bool,
		output_path: std::path::PathBuf,
		recording_config: RecordingConfig,
	) -> Result<RecordingHandle> {
		let recording_config = select_recording_device(recording_config)?;
		let frame_interval = Duration::from_secs(1)
			.checked_div(recording_config.fps)
			.ok_or_else(|| anyhow::anyhow!("recording FPS must be greater than zero"))?;
		let (stop_sender, capture_stop) = recording_stop()?;
		let (frame_sender, frame_receiver) = crossbeam_channel::bounded::<FrameMessage>(3);
		let (return_sender, return_receiver) = crossbeam_channel::bounded::<usize>(3);

		let conn = self.conn.clone();
		let wl_output = self
			.wl_outputs
			.get(output.id)
			.ok_or_else(|| anyhow::anyhow!("WlOutput not found for id {}", output.id))?
			.clone();
		let output_info = output.clone();
		let dmabuf_device = recording_config.vaapi_device.clone();
		let enable_dmabuf = matches!(
			recording_config.backend,
			crate::EncoderBackend::Vaapi | crate::EncoderBackend::Auto
		) && output.transform == crate::Transform::Normal;

		let error_sender = frame_sender.clone();
		std::thread::spawn(move || {
			let result = WlrBackend::run_capture_loop(
				&conn,
				&wl_output,
				&output_info,
				region,
				include_cursor,
				capture_stop,
				frame_sender,
				return_receiver,
				dmabuf_device,
				enable_dmabuf,
				frame_interval,
			);
			if let Err(error) = &result {
				let _ = error_sender.send(FrameMessage::Error(format!("{error:#}")));
			}
			result
		});

		let pipeline_thread = std::thread::spawn(move || -> Result<()> {
			crate::encoding::run_single_encoding_pipeline(
				output_path,
				frame_receiver,
				return_sender,
				recording_config,
			)
		});

		Ok(RecordingHandle {
			stop_sender,
			pipeline_thread,
		})
	}

	fn start_recording_all(
		&self,
		include_cursor: bool,
		output_path: std::path::PathBuf,
		recording_config: RecordingConfig,
	) -> Result<RecordingHandle> {
		let region = crate::output::bounding_region(&self.outputs)
			.ok_or::<anyhow::Error>(FramrError::NoOutputs.into())?;

		self.start_recording_region_internal(&region, include_cursor, output_path, recording_config)
	}

	fn start_recording_region_internal(
		&self,
		region: &LogicalRegion,
		include_cursor: bool,
		output_path: std::path::PathBuf,
		recording_config: RecordingConfig,
	) -> Result<RecordingHandle> {
		let recording_config = select_recording_device(recording_config)?;
		let conn = self.conn.clone();
		let outputs = self.outputs.clone();
		let wl_outputs = self.wl_outputs.clone();
		let region = *region;

		let intersecting: Vec<_> = outputs
			.iter()
			.filter_map(|output| {
				let full = LogicalRegion {
					position: output.logical_position,
					size: output.logical_size,
				};
				let intersection = full.intersection(&region)?;
				let capture_region = (intersection != full).then_some(intersection);
				Some((output, intersection, capture_region))
			})
			.collect();

		if intersecting.is_empty() {
			return Err(anyhow::anyhow!("No outputs intersect with region"));
		}

		let max_scale = intersecting
			.iter()
			.map(|(output, _, _)| output.scale.max(1))
			.max()
			.unwrap_or(1);

		let num_outputs = intersecting.len();
		let dmabuf_device = recording_config.vaapi_device.clone();
		let enable_dmabuf = false;
		let frame_interval = Duration::from_secs(1)
			.checked_div(recording_config.fps)
			.ok_or_else(|| anyhow::anyhow!("recording FPS must be greater than zero"))?;
		let (stop_sender, capture_stop) = recording_stop()?;
		let frame_senders: Vec<_> = (0..num_outputs)
			.map(|_| crossbeam_channel::bounded::<FrameMessage>(3))
			.collect();
		let frame_receivers: Vec<_> = frame_senders.iter().map(|s| s.1.clone()).collect();
		let (return_senders, return_receivers): (Vec<_>, Vec<_>) = (0..num_outputs)
			.map(|_| crossbeam_channel::bounded::<usize>(3))
			.unzip();

		for (output_idx, &(output, _, capture_region)) in intersecting.iter().enumerate() {
			let conn = conn.clone();
			let wl_outputs = wl_outputs.clone();
			let capture_stop = capture_stop.clone();
			let frame_sender = frame_senders[output_idx].0.clone();
			let return_receiver = return_receivers[output_idx].clone();
			let wl_output = wl_outputs[output.id].clone();
			let output_info = output.clone();
			let dmabuf_device = dmabuf_device.clone();

			let error_sender = frame_sender.clone();
			std::thread::spawn(move || {
				let result = WlrBackend::run_capture_loop(
					&conn,
					&wl_output,
					&output_info,
					capture_region,
					include_cursor,
					capture_stop,
					frame_sender,
					return_receiver,
					dmabuf_device,
					enable_dmabuf,
					frame_interval,
				);
				if let Err(error) = &result {
					let _ = error_sender.send(FrameMessage::Error(format!("{error:#}")));
				}
				result
			});
		}

		let placements = intersecting
			.into_iter()
			.map(|(_, intersection, _)| intersection)
			.collect();
		let pipeline_thread = std::thread::spawn(move || -> Result<()> {
			crate::encoding::run_composite_encoding_pipeline(
				output_path,
				region,
				max_scale,
				placements,
				frame_receivers,
				return_senders,
				recording_config,
			)
		});

		Ok(RecordingHandle {
			stop_sender,
			pipeline_thread,
		})
	}
}

impl WlrBackend {
	fn capture_all_outputs_raw(
		&self,
		include_cursor: bool,
		pixel_order: CapturePixelOrder,
	) -> Result<Vec<(OutputInfo, RgbaImage)>> {
		let outputs = &self.outputs;
		if outputs.is_empty() {
			return Err(FramrError::NoOutputs.into());
		}

		let mut state = MultiCaptureState::new(outputs);
		let mut event_queue = self.conn.new_event_queue::<MultiCaptureState>();
		let qh = event_queue.handle();

		let screencopy_mgr: ZwlrScreencopyManagerV1 = self
			.globals
			.bind(&qh, 3..=3, ())
			.map_err(|_| FramrError::ProtocolNotSupported("wlr-screencopy".into()))?;

		let cursor_val = if include_cursor { 1 } else { 0 };

		let frames: Vec<WlFrameGuard> = outputs
			.iter()
			.map(|output| {
				let wl_output = &self.wl_outputs[output.id];
				WlFrameGuard(screencopy_mgr.capture_output(cursor_val, wl_output, &qh, output.id))
			})
			.collect();

		while !state.all_buffer_done() {
			event_queue.blocking_dispatch(&mut state)?;
		}

		let mut buffers_files: Vec<(WlBufferGuard, std::fs::File, memmap2::Mmap, FrameFormat)> =
			Vec::with_capacity(outputs.len());

		let shm: WlShm = self.globals.bind(&qh, 1..=1, ())?;

		for (i, slot) in state.slots.iter().enumerate() {
			let frame_format = *slot
				.formats
				.first()
				.ok_or(FramrError::NoSupportedBufferFormat)?;

			let wl_fmt = pixel_format_to_wl_shm(frame_format.format);
			let (buffer, file, mmap) = allocate_shm_buffer(
				&shm,
				&qh,
				frame_format.width,
				frame_format.height,
				frame_format.stride,
				wl_fmt,
			)?;

			let buffer = WlBufferGuard(buffer);
			frames[i].copy(&buffer);
			buffers_files.push((buffer, file, mmap, frame_format));
		}

		while !state.all_finished() {
			event_queue.blocking_dispatch(&mut state)?;
		}
		drop(frames);

		let mut captured = Vec::with_capacity(outputs.len());

		for (i, ((buffer, file, mmap, frame_format), output)) in
			buffers_files.into_iter().zip(outputs.iter()).enumerate()
		{
			if state.slots[i].frame_state == FrameState::Failed {
				return Err(FramrError::FrameCaptureFailed.into());
			}

			let stride = frame_format.stride as usize;
			let row_size = frame_format.width as usize * frame_format.format.bytes_per_pixel();
			let height = frame_format.height as usize;

			let mut raw = if stride == row_size {
				mmap[..row_size * height].to_vec()
			} else {
				let mut packed = Vec::with_capacity(row_size * height);
				for row in mmap.chunks_exact(stride).take(height) {
					packed.extend_from_slice(&row[..row_size]);
				}
				packed
			};
			drop(mmap);
			drop(file);
			drop(buffer);

			let ok = match pixel_order {
				CapturePixelOrder::Bgra => convert_to_bgra(&mut raw, frame_format.format),
				CapturePixelOrder::Rgba => convert_to_rgba(&mut raw, frame_format.format).is_some(),
			};
			if !ok {
				return Err(anyhow::anyhow!("unsupported pixel format"));
			}

			let width = frame_format.width as u32;
			let height = frame_format.height as u32;

			let image = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, raw)
				.ok_or_else(|| anyhow::anyhow!("failed to create image buffer"))?;

			let image = apply_transform(image, state.slots[i].transform);
			captured.push((output.clone(), image));
		}

		Ok(captured)
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "capture loop inputs mirror the Wayland request and its channel endpoints"
	)]
	fn run_capture_loop(
		conn: &wayland_client::Connection,
		wl_output: &wayland_client::protocol::wl_output::WlOutput,
		output_info: &OutputInfo,
		region: Option<LogicalRegion>,
		include_cursor: bool,
		capture_stop: Arc<OwnedFd>,
		frame_sender: crossbeam_channel::Sender<FrameMessage>,
		return_receiver: crossbeam_channel::Receiver<usize>,
		dmabuf_device: Option<std::path::PathBuf>,
		enable_dmabuf: bool,
		frame_interval: Duration,
	) -> Result<()> {
		let (globals, mut event_queue) = registry_queue_init::<CaptureState>(conn)
			.map_err(|e| FramrError::ConnectionFailed(format!("{e}")))?;
		let qh = event_queue.handle();

		let screencopy_mgr: ZwlrScreencopyManagerV1 = globals
			.bind(&qh, 3..=3, ())
			.map_err(|_| FramrError::ProtocolNotSupported("wlr-screencopy".into()))?;

		let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
		let linux_dmabuf: Option<ZwpLinuxDmabufV1> = if enable_dmabuf {
			globals.bind(&qh, 3..=3, ()).ok()
		} else {
			None
		};
		let cursor_val = if include_cursor { 1 } else { 0 };

		let mut shm_pool = ShmPool::new(3);
		let mut dmabuf_pool = linux_dmabuf
			.as_ref()
			.and_then(|_| DmaBufPool::new(dmabuf_device.as_deref(), 3).ok());
		let mut use_dmabuf = None;
		let mut dmabuf_modifiers = Vec::new();
		let mut pool_format: Option<FrameFormat> = None;
		let mut next_capture = Instant::now();
		let mut captured = false;
		let mut region_transform = None;

		loop {
			let stopping = capture_stopped(&capture_stop, next_capture)?;
			if stopping && !captured {
				break;
			}
			next_capture += frame_interval;
			let now = Instant::now();
			if next_capture <= now {
				next_capture = now + frame_interval;
			}

			while let Ok(idx) = return_receiver.try_recv() {
				if use_dmabuf == Some(true) {
					if let Some(slot) = dmabuf_pool
						.as_mut()
						.and_then(|pool| pool.slots.get_mut(idx))
					{
						slot.in_use = false;
					}
				} else if let Some(slot) = shm_pool.slots.get_mut(idx) {
					slot.in_use = false;
				}
			}

			let detect_region_transform = region.is_some()
				&& output_info.transform != crate::Transform::Normal
				&& region_transform.is_none();
			let capture_region = if detect_region_transform {
				None
			} else {
				region
			};
			let mut state = CaptureState {
				output_transform: output_info.transform,
				hardware_size: (
					output_info.physical_size.width as i32,
					output_info.physical_size.height as i32,
				),
				is_region: capture_region.is_some(),
				dmabuf_modifiers: std::mem::take(&mut dmabuf_modifiers),
				..Default::default()
			};
			let frame = WlFrameGuard(if let Some(region) = capture_region {
				let local_x = region.position.x - output_info.logical_position.x;
				let local_y = region.position.y - output_info.logical_position.y;
				screencopy_mgr.capture_output_region(
					cursor_val,
					wl_output,
					local_x,
					local_y,
					region.size.width as i32,
					region.size.height as i32,
					&qh,
					(),
				)
			} else {
				screencopy_mgr.capture_output(cursor_val, wl_output, &qh, ())
			});

			while !state.buffer_done {
				event_queue.blocking_dispatch(&mut state)?;
			}

			dmabuf_modifiers = std::mem::take(&mut state.dmabuf_modifiers);
			if detect_region_transform {
				region_transform = Some(state.transform);
				next_capture = Instant::now();
				continue;
			}
			let transform = region_transform.unwrap_or(state.transform);
			let dmabuf_format = state.dmabuf_formats.iter().find(|format| {
				dmabuf_modifiers.iter().any(|(fourcc, modifier)| {
					drm_fourcc::DrmFourcc::try_from(*fourcc)
						.ok()
						.and_then(crate::backend::wlr::dmabuf::convert_format)
						== Some(format.format)
						&& *modifier == 0
				})
			});
			let use_dma = *use_dmabuf.get_or_insert_with(|| {
				dmabuf_format.is_some() && dmabuf_pool.is_some() && linux_dmabuf.is_some()
			});
			let frame_format = *(if use_dma {
				dmabuf_format
			} else {
				state.formats.first()
			}
			.ok_or(FramrError::NoSupportedBufferFormat)?);

			if let Some(ref f) = pool_format {
				if f.format != frame_format.format
					|| f.width != frame_format.width
					|| f.height != frame_format.height
				{
					return Err(FramrError::ResolutionChanged.into());
				}
			} else {
				pool_format = Some(frame_format);
			}

			let buffer_idx = if use_dma {
				let pool = dmabuf_pool
					.as_mut()
					.ok_or_else(|| anyhow::anyhow!("DMA-BUF pool unavailable"))?;
				if let Some(index) = pool.slots.iter().position(|slot| !slot.in_use) {
					pool.slots[index].in_use = true;
					index
				} else if pool.slots.len() < 3 {
					pool.get_slot(
						linux_dmabuf
							.as_ref()
							.ok_or_else(|| anyhow::anyhow!("linux-dmabuf unavailable"))?,
						&qh,
						frame_format,
					)?
				} else {
					let index = return_receiver.recv()?;
					pool.slots[index].in_use = true;
					index
				}
			} else {
				let wl_fmt = pixel_format_to_wl_shm(frame_format.format);
				match shm_pool.get_slot(
					&shm,
					&qh,
					frame_format.width,
					frame_format.height,
					frame_format.stride,
					wl_fmt,
				) {
					Ok(idx) => idx,
					Err(ShmPoolError::PoolFull) => match return_receiver.recv() {
						Ok(idx) => {
							if let Some(slot) = shm_pool.slots.get_mut(idx) {
								slot.in_use = false;
							}
							idx
						}
						Err(_) => break,
					},
					Err(e) => return Err(e.into()),
				}
			};

			let buffer: &wayland_client::protocol::wl_buffer::WlBuffer = if use_dma {
				let pool = dmabuf_pool
					.as_ref()
					.ok_or_else(|| anyhow::anyhow!("DMA-BUF pool unavailable"))?;
				&pool.slots[buffer_idx].buffer
			} else {
				let slot = &mut shm_pool.slots[buffer_idx];
				slot.in_use = true;
				&slot.buffer
			};

			if captured && !stopping {
				frame.copy_with_damage(buffer);
				if !wait_for_damage(&mut event_queue, &mut state, &capture_stop)? {
					drop(frame);
					if use_dma {
						if let Some(pool) = &mut dmabuf_pool {
							pool.slots[buffer_idx].in_use = false;
						}
					} else {
						shm_pool.slots[buffer_idx].in_use = false;
					}
					continue;
				}
			} else {
				frame.copy(buffer);
				while state.frame_state == FrameState::Pending {
					event_queue.blocking_dispatch(&mut state)?;
				}
			}

			if state.frame_state == FrameState::Failed {
				return Err(FramrError::FrameCaptureFailed.into());
			}

			let pts_nanos = (state.tv_sec_hi as u64) << 32 | (state.tv_sec_lo as u64);
			let pts = pts_nanos * 1_000_000_000 + (state.tv_nsec as u64);

			let captured_frame = if use_dma {
				let slot = &dmabuf_pool
					.as_ref()
					.ok_or_else(|| anyhow::anyhow!("DMA-BUF pool unavailable"))?
					.slots[buffer_idx];
				Frame {
					format: slot.format,
					transform,
					timestamp: std::time::Duration::from_nanos(pts),
					data: FrameData::DmaBuf(slot.data.clone()),
				}
			} else {
				let slot = &shm_pool.slots[buffer_idx];
				Frame::from_shm(
					slot.mmap.clone(),
					frame_format,
					transform,
					std::time::Duration::from_nanos(pts),
				)
			};
			if frame_sender
				.send(FrameMessage::Frame {
					frame: captured_frame,
					slot: buffer_idx,
				})
				.is_err() || stopping
			{
				break;
			}
			captured = true;
		}

		Ok(())
	}
}

fn recording_stop() -> Result<(crossbeam_channel::Sender<()>, Arc<OwnedFd>)> {
	let (stop_sender, stop_receiver) = crossbeam_channel::bounded(1);
	let (capture_stop, wake) = pipe_with(PipeFlags::CLOEXEC)?;
	std::thread::spawn(move || {
		let _ = stop_receiver.recv();
		drop(wake);
	});
	Ok((stop_sender, Arc::new(capture_stop)))
}

fn capture_stopped(stop: &OwnedFd, deadline: Instant) -> Result<bool> {
	let mut fds = [PollFd::new(stop, PollFlags::IN)];
	loop {
		let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
		match poll(&mut fds, Some(&timeout)) {
			Ok(ready) => return Ok(ready != 0),
			Err(Errno::INTR) => {}
			Err(err) => return Err(err.into()),
		}
	}
}

fn wait_for_damage(
	event_queue: &mut EventQueue<CaptureState>,
	state: &mut CaptureState,
	stop: &OwnedFd,
) -> Result<bool> {
	loop {
		event_queue.dispatch_pending(state)?;
		if state.frame_state != FrameState::Pending {
			return Ok(true);
		}
		event_queue.flush()?;
		if let Some(guard) = event_queue.prepare_read() {
			let mut fds = [
				PollFd::new(stop, PollFlags::IN),
				PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN),
			];
			match poll(&mut fds, None) {
				Ok(_) => {}
				Err(Errno::INTR) => continue,
				Err(err) => return Err(err.into()),
			}
			if !fds[0].revents().is_empty() {
				return Ok(false);
			}
			match guard.read() {
				Ok(_) => {}
				Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
				Err(err) => return Err(err.into()),
			}
		}
	}
}
