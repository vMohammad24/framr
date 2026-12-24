use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::pod::{Pod, PodPropFlags, PropertyFlags};
use spa::utils::Id;

use crate::{
	DmaBuf, DmaBufPlane, EncoderBackend, Frame, FrameData, FrameFormat, PixelFormat,
	RecordingConfig, Transform,
};

pub(super) struct CapturedFrame {
	pub frame: Frame,
	release: Option<(u64, pw::channel::Sender<u64>)>,
}

impl CapturedFrame {
	pub(super) fn wait_for_gpu(&mut self) -> Result<()> {
		let FrameData::DmaBuf(dmabuf) = &self.frame.data else {
			return Ok(());
		};
		let result = dmabuf.wait_writable();
		if result.is_err() {
			self.release.take();
		}
		result
	}
}

impl Drop for CapturedFrame {
	fn drop(&mut self) {
		if let Some((id, sender)) = self.release.take() {
			let _ = sender.send(id);
		}
	}
}

struct StreamData {
	format: spa::param::video::VideoInfoRaw,
	frames: crossbeam_channel::Sender<CapturedFrame>,
	next_buffer_id: u64,
	dmabuf: bool,
	tried_shm: bool,
	started: Instant,
	timestamps: TimestampClock,
}

enum TimestampClock {
	Uninitialized,
	PipeWire {
		pts_origin: Duration,
		elapsed_origin: Duration,
	},
	Monotonic,
}

impl TimestampClock {
	fn resolve(&mut self, pipewire_pts: Option<Duration>, elapsed: Duration) -> Duration {
		match self {
			Self::Uninitialized => match pipewire_pts {
				Some(pts_origin) => {
					*self = Self::PipeWire {
						pts_origin,
						elapsed_origin: elapsed,
					};
					elapsed
				}
				None => {
					*self = Self::Monotonic;
					elapsed
				}
			},
			Self::PipeWire {
				pts_origin,
				elapsed_origin,
			} => pipewire_pts.map_or(elapsed, |pts| {
				if pts >= *pts_origin {
					elapsed_origin.saturating_add(pts - *pts_origin)
				} else {
					elapsed_origin.saturating_sub(*pts_origin - pts)
				}
			}),
			Self::Monotonic => elapsed,
		}
	}
}

enum Control {
	Stop,
}

pub(super) struct PipeWireBuffer<'a> {
	stream: &'a pw::stream::Stream,
	raw: NonNull<pw::sys::pw_buffer>,
}

impl<'a> PipeWireBuffer<'a> {
	pub(super) fn dequeue(stream: &'a pw::stream::Stream) -> Option<Self> {
		NonNull::new(unsafe { stream.dequeue_raw_buffer() }).map(|raw| Self { stream, raw })
	}

	fn timestamp(&self) -> Option<Duration> {
		let buffer = unsafe { self.raw.as_ref().buffer.as_ref() }?;
		let metas = if buffer.n_metas == 0 || buffer.metas.is_null() {
			&[]
		} else {
			unsafe { std::slice::from_raw_parts(buffer.metas, buffer.n_metas as usize) }
		};
		let meta = metas.iter().find(|meta| {
			meta.type_ == spa::sys::SPA_META_Header
				&& meta.size as usize >= std::mem::size_of::<spa::sys::spa_meta_header>()
				&& !meta.data.is_null()
		})?;
		let header = unsafe { &*meta.data.cast::<spa::sys::spa_meta_header>() };
		(header.pts >= 0).then(|| Duration::from_nanos(header.pts as u64))
	}

	fn first_data(&self) -> Option<&spa::sys::spa_data> {
		let buffer = unsafe { self.raw.as_ref().buffer.as_ref() }?;
		if buffer.n_datas == 0 || buffer.datas.is_null() {
			return None;
		}
		unsafe { buffer.datas.as_ref() }
	}

	pub(super) fn data(&self) -> Option<(&[u8], spa::sys::spa_chunk)> {
		let data = self.first_data()?;
		let chunk = unsafe { data.chunk.as_ref() }?;
		if data.data.is_null() || data.maxsize == 0 {
			return None;
		}
		let mapped =
			unsafe { std::slice::from_raw_parts(data.data.cast::<u8>(), data.maxsize as usize) };
		Some((mapped, *chunk))
	}

	fn corrupted(&self) -> bool {
		self.first_data()
			.and_then(|data| unsafe { data.chunk.as_ref() })
			.is_some_and(|chunk| chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0)
	}

	fn capture_dmabuf(&self, width: u32, modifier: u64) -> Option<DmaBuf> {
		let buffer = unsafe { self.raw.as_ref().buffer.as_ref() }?;
		let data = self.first_data()?;
		if buffer.n_datas != 1 || data.type_ != spa::sys::SPA_DATA_DmaBuf {
			return None;
		}
		let chunk = unsafe { data.chunk.as_ref() }?;
		let stride = u32::try_from(chunk.stride).ok()?;
		if stride < width.checked_mul(4)? || stride > i32::MAX as u32 || modifier != 0 {
			return None;
		}
		let offset = data.mapoffset.checked_add(chunk.offset)?;
		let fd = i32::try_from(data.fd).ok().filter(|fd| *fd >= 0)?;
		let fd = unsafe { BorrowedFd::borrow_raw(fd) }
			.try_clone_to_owned()
			.ok()?;
		Some(DmaBuf {
			planes: vec![DmaBufPlane {
				fd: Arc::new(fd),
				offset,
				stride,
			}],
			modifier,
		})
	}

	fn defer_queue(self) -> NonNull<pw::sys::pw_buffer> {
		ManuallyDrop::new(self).raw
	}
}

impl Drop for PipeWireBuffer<'_> {
	fn drop(&mut self) {
		unsafe { self.stream.queue_raw_buffer(self.raw.as_ptr()) };
	}
}

fn pixel_format(format: spa::param::video::VideoFormat) -> Option<PixelFormat> {
	match format {
		spa::param::video::VideoFormat::BGRx => Some(PixelFormat::Xrgb8888),
		spa::param::video::VideoFormat::BGRA => Some(PixelFormat::Argb8888),
		spa::param::video::VideoFormat::RGBx => Some(PixelFormat::Xbgr8888),
		spa::param::video::VideoFormat::RGBA => Some(PixelFormat::Abgr8888),
		_ => None,
	}
}

pub(crate) fn run_pipewire_encoding_pipeline(
	node_id: u32,
	output_path: PathBuf,
	stop_receiver: crossbeam_channel::Receiver<()>,
	recording_config: RecordingConfig,
) -> Result<()> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None)?;
	let context = pw::context::ContextRc::new(&mainloop, None)?;
	let core = context.connect_rc(None)?;
	let registry = core.get_registry()?;
	let stream_error = std::sync::Arc::new(std::sync::Mutex::new(None));
	let error_for_registry = stream_error.clone();
	let loop_for_registry = mainloop.downgrade();
	// PipeWire can leave the capture stream paused after the source node disappears.
	let _registry_listener = registry
		.add_listener_local()
		.global_remove(move |id| {
			if id != node_id {
				return;
			}
			if let Ok(mut error) = error_for_registry.lock() {
				*error = Some("PipeWire video source disconnected".to_owned());
			}
			if let Some(mainloop) = loop_for_registry.upgrade() {
				mainloop.quit();
			}
		})
		.register();
	let dmabuf_enabled = matches!(
		recording_config.backend,
		EncoderBackend::Auto | EncoderBackend::Vaapi
	) && crate::gpu::render_node(recording_config.vaapi_device.as_deref())
		.is_ok();
	let format = video_format();
	let shm_format = Rc::new(serialize_param(format.clone())?);
	let fallback_format = shm_format.clone();
	let pending_buffers = Rc::new(RefCell::new(
		HashMap::<u64, NonNull<pw::sys::pw_buffer>>::new(),
	));
	let (return_buffer, returned_buffers) = pw::channel::channel();
	let (frame_sender, frame_receiver) = crossbeam_channel::bounded(3);
	let (encoder_finished, encoder_done) = pw::channel::channel();
	let loop_for_encoder = mainloop.clone();
	let _encoder_done = encoder_done.attach(mainloop.loop_(), move |()| loop_for_encoder.quit());
	let encoder_thread = std::thread::spawn(move || {
		let result =
			super::run_frame_encoding_pipeline(output_path, frame_receiver, recording_config);
		let _ = encoder_finished.send(());
		result
	});
	let stream = pw::stream::StreamRc::new(
		core.clone(),
		"libframr",
		properties! {
			*pw::keys::MEDIA_TYPE => "Video",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Screen",
		},
	)?;
	let error_for_callback = stream_error.clone();
	let loop_for_state = mainloop.downgrade();
	let loop_for_params = mainloop.downgrade();
	let loop_for_process = mainloop.downgrade();
	let error_for_process = stream_error.clone();
	let error_for_params = stream_error.clone();
	let buffers_to_remove = pending_buffers.clone();
	let buffers_to_release = pending_buffers.clone();
	let stream_for_release = stream.clone();
	let returned_buffers = returned_buffers.attach(mainloop.loop_(), move |id| {
		let buffer = buffers_to_release.borrow_mut().remove(&id);
		if let Some(buffer) = buffer {
			unsafe { stream_for_release.queue_raw_buffer(buffer.as_ptr()) };
		}
	});
	let listener = stream
		.add_local_listener_with_user_data(StreamData {
			format: Default::default(),
			frames: frame_sender,
			next_buffer_id: 0,
			dmabuf: false,
			tried_shm: false,
			started: Instant::now(),
			timestamps: TimestampClock::Uninitialized,
		})
		.state_changed(move |_, _, previous, state| {
			let error = match state {
				pw::stream::StreamState::Error(error) => error,
				pw::stream::StreamState::Unconnected
					if matches!(
						previous,
						pw::stream::StreamState::Streaming | pw::stream::StreamState::Paused
					) =>
				{
					"PipeWire video source disconnected".to_owned()
				}
				_ => return,
			};
			if let Ok(mut stored) = error_for_callback.lock() {
				*stored = Some(error);
			}
			if let Some(mainloop) = loop_for_state.upgrade() {
				mainloop.quit();
			}
		})
		.remove_buffer(move |_, _, buffer| {
			buffers_to_remove
				.borrow_mut()
				.retain(|_, pending: &mut NonNull<pw::sys::pw_buffer>| pending.as_ptr() != buffer);
		})
		.param_changed(move |stream, data, id, param| {
			let Some(param) = param else {
				return;
			};
			if id != spa::param::ParamType::Format.as_raw() {
				return;
			}
			if spa::param::format_utils::parse_format(param).ok()
				!= Some((
					spa::param::format::MediaType::Video,
					spa::param::format::MediaSubtype::Raw,
				)) {
				return;
			}
			if data.format.parse(param).is_err() {
				return;
			}
			let modifier = param.as_object().ok().and_then(|object| {
				object.find_prop(Id(
					spa::param::format::FormatProperties::VideoModifier.as_raw()
				))
			});
			if modifier.is_some_and(|prop| {
				data.tried_shm || prop.flags().contains(PodPropFlags::DONT_FIXATE)
			}) {
				return;
			}
			data.dmabuf = dmabuf_enabled && modifier.is_some();
			if dmabuf_enabled && let Err(error) = update_buffer_type(stream, data.dmabuf) {
				if let Ok(mut stored) = error_for_params.lock() {
					*stored = Some(error.to_string());
				}
				if let Some(mainloop) = loop_for_params.upgrade() {
					mainloop.quit();
				}
			}
		})
		.process(move |stream, state| {
			let Some(buffer) = PipeWireBuffer::dequeue(stream) else {
				return;
			};
			if buffer.corrupted() || (state.tried_shm && state.dmabuf) {
				return;
			}
			let size = state.format.size();
			let Some(format) = pixel_format(state.format.format()) else {
				return;
			};
			let pipewire_pts = buffer.timestamp();
			let timestamp = state
				.timestamps
				.resolve(pipewire_pts, state.started.elapsed());
			let frame_format = FrameFormat {
				format,
				width: size.width as i32,
				height: size.height as i32,
				stride: 0,
			};
			let captured = if state.dmabuf {
				let Some(dmabuf) = buffer.capture_dmabuf(size.width, state.format.modifier())
				else {
					drop(buffer);
					if state.next_buffer_id == 0 && !state.tried_shm {
						state.tried_shm = true;
						if let Some(param) = Pod::from_bytes(&fallback_format)
							&& stream.update_params(&mut [param]).is_ok()
						{
							return;
						}
					}
					if let Ok(mut error) = error_for_process.lock() {
						*error = Some("Unsupported PipeWire DMA-BUF layout".to_owned());
					}
					if let Some(mainloop) = loop_for_process.upgrade() {
						mainloop.quit();
					}
					return;
				};
				let stride = dmabuf.planes[0].stride as i32;
				let frame = Frame::from_dmabuf(
					dmabuf,
					FrameFormat {
						stride,
						..frame_format
					},
					Transform::Normal,
					timestamp,
				);
				let id = state.next_buffer_id;
				state.next_buffer_id = id.wrapping_add(1);
				pending_buffers
					.borrow_mut()
					.insert(id, buffer.defer_queue());
				CapturedFrame {
					frame,
					release: Some((id, return_buffer.clone())),
				}
			} else {
				let Some((mapped, chunk)) = buffer.data() else {
					return;
				};
				let offset = chunk.offset as usize;
				let stride = chunk.stride.unsigned_abs().max(size.width * 4);
				let length = stride as usize * size.height as usize;
				if (chunk.size as usize) < length {
					return;
				}
				let Some(bytes) = offset
					.checked_add(length)
					.and_then(|end| mapped.get(offset..end))
				else {
					return;
				};
				let frame = Frame::from_owned(
					bytes.to_vec(),
					FrameFormat {
						stride: stride as i32,
						..frame_format
					},
					Transform::Normal,
					timestamp,
				);
				CapturedFrame {
					frame,
					release: None,
				}
			};
			if let Err(crossbeam_channel::TrySendError::Disconnected(_)) =
				state.frames.try_send(captured)
				&& let Some(mainloop) = loop_for_process.upgrade()
			{
				mainloop.quit();
			}
		})
		.register()?;

	let mut formats = Vec::new();
	if dmabuf_enabled {
		let mut dmabuf = format.clone();
		dmabuf.properties.push(spa::pod::Property {
			key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
			flags: PropertyFlags::MANDATORY
				| PropertyFlags::from_bits_retain(spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE),
			value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
				spa::utils::ChoiceFlags::empty(),
				spa::utils::ChoiceEnum::Enum {
					default: 0,
					alternatives: vec![0],
				},
			))),
		});
		formats.push(serialize_param(dmabuf)?);
	}
	formats.push(shm_format.as_ref().clone());
	let mut params = formats
		.iter()
		.map(|bytes| Pod::from_bytes(bytes).ok_or_else(|| anyhow!("invalid PipeWire format")))
		.collect::<Result<Vec<_>>>()?;
	stream.connect(
		spa::utils::Direction::Input,
		Some(node_id),
		pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
		&mut params,
	)?;

	let (control_sender, control_receiver) = pw::channel::channel();
	let loop_for_control = mainloop.clone();
	let attached = control_receiver.attach(mainloop.loop_(), move |_: Control| {
		loop_for_control.quit();
	});
	std::thread::spawn(move || {
		let _ = stop_receiver.recv();
		let _ = control_sender.send(Control::Stop);
	});
	mainloop.run();
	drop(attached);
	drop(listener);
	let encoder_result = encoder_thread
		.join()
		.map_err(|_| anyhow!("FFmpeg encoder thread panicked"))?;
	drop(returned_buffers);
	drop(stream);
	if let Some(error) = stream_error.lock().ok().and_then(|mut error| error.take()) {
		if encoder_result.is_err() {
			return encoder_result.context(format!("PipeWire stream failed: {error}"));
		}
		eprintln!("Recording interrupted: {error}");
	}
	encoder_result
}

fn video_format() -> spa::pod::Object {
	spa::pod::object!(
		spa::utils::SpaTypes::ObjectParamFormat,
		spa::param::ParamType::EnumFormat,
		spa::pod::property!(
			spa::param::format::FormatProperties::MediaType,
			Id,
			spa::param::format::MediaType::Video
		),
		spa::pod::property!(
			spa::param::format::FormatProperties::MediaSubtype,
			Id,
			spa::param::format::MediaSubtype::Raw
		),
		spa::pod::property!(
			spa::param::format::FormatProperties::VideoFormat,
			Choice,
			Enum,
			Id,
			spa::param::video::VideoFormat::BGRx,
			spa::param::video::VideoFormat::BGRx,
			spa::param::video::VideoFormat::BGRA,
			spa::param::video::VideoFormat::RGBx,
			spa::param::video::VideoFormat::RGBA,
		),
	)
}

fn serialize_param(param: spa::pod::Object) -> Result<Vec<u8>> {
	Ok(spa::pod::serialize::PodSerializer::serialize(
		std::io::Cursor::new(Vec::new()),
		&spa::pod::Value::Object(param),
	)?
	.0
	.into_inner())
}

fn update_buffer_type(stream: &pw::stream::Stream, dmabuf: bool) -> Result<()> {
	let data_type = if dmabuf {
		1 << spa::sys::SPA_DATA_DmaBuf
	} else {
		(1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
	};
	let params = serialize_param(spa::pod::Object {
		type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
		id: spa::sys::SPA_PARAM_Buffers,
		properties: vec![
			spa::pod::Property {
				key: spa::sys::SPA_PARAM_BUFFERS_blocks,
				flags: PropertyFlags::empty(),
				value: spa::pod::Value::Int(1),
			},
			spa::pod::Property {
				key: spa::sys::SPA_PARAM_BUFFERS_dataType,
				flags: PropertyFlags::empty(),
				value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
					spa::utils::ChoiceFlags::empty(),
					spa::utils::ChoiceEnum::Flags {
						default: data_type,
						flags: Vec::new(),
					},
				))),
			},
		],
	})?;
	stream
		.update_params(&mut [Pod::from_bytes(&params)
			.ok_or_else(|| anyhow!("invalid PipeWire buffer parameters"))?])?;
	Ok(())
}
