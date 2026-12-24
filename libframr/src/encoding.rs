mod audio;
mod converter;
mod pipewire;
mod vaapi;
mod vaapi_vpp;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};

use anyhow::{Context, Result, anyhow};
use ffmpeg::codec;
use ffmpeg::format::Pixel;
use ffmpeg::{Dictionary, Packet, Rational};
use ffmpeg_next as ffmpeg;

use crate::{EncoderBackend, Frame, FrameData, LogicalRegion, RecordingConfig, VideoEncoder};
use converter::{FrameConverter, is_ten_bit, output_size, packed_format, packed_frame};
use vaapi::VaapiFrames;

pub(crate) enum FrameMessage {
	Frame { frame: Frame, slot: usize },
	Error(anyhow::Error),
}

impl FrameMessage {
	fn into_frame(self) -> Result<(Frame, usize)> {
		match self {
			Self::Frame { frame, slot } => Ok((frame, slot)),
			Self::Error(error) => Err(error),
		}
	}
}

struct TimestampTimeline {
	origin: Option<(Duration, Instant)>,
	last_pts: Option<i64>,
	fps: u32,
}

impl TimestampTimeline {
	fn new(fps: u32) -> Self {
		Self {
			origin: None,
			last_pts: None,
			fps,
		}
	}

	fn pts(&mut self, timestamp: Duration) -> Option<i64> {
		let (origin, _) = *self
			.origin
			.get_or_insert_with(|| (timestamp, Instant::now()));
		let elapsed = timestamp.saturating_sub(origin).as_nanos();
		let pts = elapsed.saturating_mul(u128::from(self.fps)) / 1_000_000_000;
		let pts = i64::try_from(pts).unwrap_or(i64::MAX);
		if self.last_pts.is_some_and(|last| pts <= last) {
			return None;
		}
		self.last_pts = Some(pts);
		Some(pts)
	}

	fn interruption_pts(&mut self) -> Option<i64> {
		let (origin, started) = self.origin?;
		self.pts(origin.saturating_add(started.elapsed()))
	}

	fn next_timestamp(&self) -> Option<Duration> {
		let (origin, _) = self.origin?;
		let next_pts = self.last_pts?.checked_add(1)? as u128;
		let nanos = (next_pts * 1_000_000_000).div_ceil(u128::from(self.fps.max(1)));
		let elapsed = Duration::new(
			(nanos / 1_000_000_000) as u64,
			(nanos % 1_000_000_000) as u32,
		);
		Some(origin.saturating_add(elapsed))
	}
}

enum ActiveBackend {
	Software(FrameConverter),
	Vaapi(VaapiFrames),
}

#[derive(Clone, Copy)]
enum VideoInput<'a> {
	Capture(&'a Frame),
	Composite {
		width: u32,
		height: u32,
		tiles: &'a [CompositeOutput],
		frames: &'a [(Frame, usize)],
		direct: bool,
	},
}

struct VideoWriter {
	output: ffmpeg::format::context::Output,
	encoder: ffmpeg::encoder::video::Encoder,
	backend: ActiveBackend,
	stream_index: usize,
	encoder_time_base: Rational,
	stream_time_base: Rational,
	audio: Vec<audio::Track>,
}

impl VideoWriter {
	fn new(path: &Path, first_frame: &Frame, config: &RecordingConfig) -> Result<Self> {
		Self::new_with_input(path, VideoInput::Capture(first_frame), config)
	}

	fn new_with_input(
		path: &Path,
		input: VideoInput<'_>,
		config: &RecordingConfig,
	) -> Result<Self> {
		if config.fps == 0 {
			return Err(anyhow!("recording FPS must be greater than zero"));
		}
		ffmpeg::init().context("failed to initialize FFmpeg")?;
		let audio_origin = Instant::now();
		let sources = [
			(config.audio.as_deref(), true),
			(config.mic.as_deref(), false),
		];
		let mut captures = Vec::new();
		for (target, monitor) in sources {
			if let Some(target) = target {
				captures.push((audio::Capture::new(target, monitor)?, monitor));
			}
		}
		let mut writer = match config.backend {
			EncoderBackend::Software => {
				Self::new_with_backend(path, input, config, EncoderBackend::Software)
			}
			EncoderBackend::Vaapi => {
				Self::new_with_backend(path, input, config, EncoderBackend::Vaapi)
			}
			EncoderBackend::Nvenc => {
				Self::new_with_backend(path, input, config, EncoderBackend::Nvenc)
			}
			EncoderBackend::Auto => {
				Self::new_with_backend(path, input, config, EncoderBackend::Vaapi).or_else(|_| {
					if config.encoder == VideoEncoder::VP9 {
						Self::new_with_backend(path, input, config, EncoderBackend::Software)
					} else {
						Self::new_with_backend(path, input, config, EncoderBackend::Nvenc).or_else(
							|_| {
								Self::new_with_backend(
									path,
									input,
									config,
									EncoderBackend::Software,
								)
							},
						)
					}
				})
			}
		}?;
		for (capture, monitor) in captures {
			writer.audio.push(audio::Track::new(
				&mut writer.output,
				config.container,
				audio_origin,
				capture,
				monitor,
			)?);
		}
		writer.output.write_header()?;
		writer.stream_time_base = writer
			.output
			.stream(writer.stream_index)
			.ok_or_else(|| anyhow!("FFmpeg output stream disappeared"))?
			.time_base();
		Ok(writer)
	}

	fn new_with_backend(
		path: &Path,
		input: VideoInput<'_>,
		config: &RecordingConfig,
		backend: EncoderBackend,
	) -> Result<Self> {
		let use_vaapi = backend == EncoderBackend::Vaapi;
		let (visible_width, visible_height) = match input {
			VideoInput::Capture(frame) => output_size(frame),
			VideoInput::Composite { width, height, .. } => (width, height),
		};
		let visible_width = visible_width.max(1);
		let visible_height = visible_height.max(1);
		let width = align_chroma(visible_width.max(2));
		let height = align_chroma(visible_height.max(2));
		let ten_bit =
			matches!(input, VideoInput::Capture(frame) if is_ten_bit(frame.format.format));
		let vaapi_format = if ten_bit { Pixel::P010LE } else { Pixel::NV12 };
		let encoder_format = match (backend, config.encoder, ten_bit) {
			(EncoderBackend::Vaapi, _, _) => Pixel::VAAPI,
			(EncoderBackend::Nvenc, _, false) => Pixel::NV12,
			(EncoderBackend::Nvenc, _, true) => Pixel::P010LE,
			(EncoderBackend::Software, VideoEncoder::H264, false) => Pixel::NV12,
			(EncoderBackend::Software, VideoEncoder::H264, true) => Pixel::YUV420P10LE,
			(EncoderBackend::Software, VideoEncoder::AV1, false) => Pixel::YUV420P,
			(EncoderBackend::Software, VideoEncoder::AV1, true) => Pixel::YUV420P10LE,
			(EncoderBackend::Software, VideoEncoder::VP9, false) => Pixel::YUV420P,
			(EncoderBackend::Software, VideoEncoder::VP9, true) => Pixel::YUV420P10LE,
			(EncoderBackend::Auto, _, _) => {
				return Err(anyhow!(
					"automatic backend must be resolved before configuring encoder"
				));
			}
		};
		let codec_name = match (backend, config.encoder) {
			(EncoderBackend::Vaapi, VideoEncoder::H264) => "h264_vaapi",
			(EncoderBackend::Vaapi, VideoEncoder::AV1) => "av1_vaapi",
			(EncoderBackend::Vaapi, VideoEncoder::VP9) => "vp9_vaapi",
			(EncoderBackend::Nvenc, VideoEncoder::H264) => "h264_nvenc",
			(EncoderBackend::Nvenc, VideoEncoder::AV1) => "av1_nvenc",
			(EncoderBackend::Nvenc, VideoEncoder::VP9) => {
				return Err(anyhow!("NVENC does not support VP9 encoding"));
			}
			(EncoderBackend::Software, VideoEncoder::H264) => "libx264",
			(EncoderBackend::Software, VideoEncoder::AV1) => {
				["libsvtav1", "librav1e", "libaom-av1"]
					.into_iter()
					.find(|name| ffmpeg::encoder::find_by_name(name).is_some())
					.ok_or_else(|| anyhow!("no FFmpeg AV1 software encoder is available"))?
			}
			(EncoderBackend::Software, VideoEncoder::VP9) => "libvpx-vp9",
			(EncoderBackend::Auto, _) => {
				return Err(anyhow!(
					"automatic backend must be resolved before opening encoder"
				));
			}
		};
		let codec = ffmpeg::encoder::find_by_name(codec_name)
			.ok_or_else(|| anyhow!("FFmpeg encoder {codec_name} is unavailable"))?;
		let mut output = ffmpeg::format::output_as(path, config.container.muxer())
			.with_context(|| format!("failed to create output {}", path.display()))?;
		let global_header = output
			.format()
			.flags()
			.contains(ffmpeg::format::Flags::GLOBAL_HEADER);
		let encoder_time_base = Rational(1, config.fps as i32);
		let mut encoder = codec::context::Context::new_with_codec(codec)
			.encoder()
			.video()?;
		encoder.set_width(width);
		encoder.set_height(height);
		encoder.set_format(encoder_format);
		encoder.set_time_base(encoder_time_base);
		encoder.set_frame_rate(Some(Rational(config.fps as i32, 1)));
		encoder.set_bit_rate(config.bitrate as usize * 1000);
		encoder.set_gop(config.keyframe_interval);
		encoder.set_max_b_frames(0);
		if global_header {
			encoder.set_flags(codec::Flags::GLOBAL_HEADER);
		}
		if let Some(threads) = config.threads {
			encoder.set_threading(codec::threading::Config::count(threads as usize));
		}

		let mut options = Dictionary::new();
		match (backend, config.encoder) {
			(EncoderBackend::Nvenc, VideoEncoder::H264 | VideoEncoder::AV1) => {
				options.set("preset", config.speed.nvenc_preset());
			}
			(EncoderBackend::Software, VideoEncoder::H264) => {
				options.set("preset", config.speed.software_preset());
				options.set("tune", config.tune.as_ref());
			}
			(EncoderBackend::Software, VideoEncoder::AV1) => match codec_name {
				"libsvtav1" => options.set("preset", &config.speed.av1_preset().to_string()),
				"librav1e" => options.set("speed", &config.speed.av1_preset().min(10).to_string()),
				_ => options.set("cpu-used", &config.speed.av1_preset().min(8).to_string()),
			},
			(EncoderBackend::Software, VideoEncoder::VP9) => {
				options.set("deadline", "good");
				options.set("cpu-used", &config.speed.vp9_cpu_used().to_string());
			}
			_ => {}
		}

		let backend = if use_vaapi {
			let frames = match input {
				VideoInput::Composite {
					tiles,
					frames,
					direct: true,
					..
				} => VaapiFrames::direct_composite(
					&mut encoder,
					config.vaapi_device.as_deref(),
					width,
					height,
					tiles,
					frames,
				)?,
				VideoInput::Composite { tiles, frames, .. } => VaapiFrames::composite(
					&mut encoder,
					config.vaapi_device.as_deref(),
					width,
					height,
					config.fps,
					tiles,
					frames,
				)?,
				VideoInput::Capture(first_frame) => {
					let open_frames = |encoder: &mut ffmpeg::encoder::video::Video, dmabuf| {
						VaapiFrames::new(
							encoder,
							config.vaapi_device.as_deref(),
							vaapi_format,
							width,
							height,
							visible_width,
							visible_height,
							packed_format(first_frame),
							visible_width,
							visible_height,
							config.fps,
							dmabuf,
						)
					};
					if matches!(&first_frame.data, FrameData::DmaBuf(_))
						&& first_frame.transform == crate::Transform::Normal
					{
						open_frames(&mut encoder, true)
							.and_then(|frames| {
								frames.import_dmabuf(first_frame, 0)?;
								Ok(frames)
							})
							.or_else(|_| open_frames(&mut encoder, false))?
					} else {
						open_frames(&mut encoder, false)?
					}
				}
			};
			ActiveBackend::Vaapi(frames)
		} else {
			ActiveBackend::Software(FrameConverter::new_padded(
				visible_width,
				visible_height,
				width,
				height,
				encoder_format,
			))
		};
		let encoder = encoder.open_as_with(codec, options).with_context(|| {
			format!("failed to open FFmpeg encoder {codec_name} for {width}x{height}")
		})?;
		let stream_index = {
			let mut stream = output.add_stream(codec)?;
			stream.set_time_base(encoder_time_base);
			stream.set_parameters(&encoder);
			set_stream_cropping(&mut stream, height - visible_height, width - visible_width)?;
			stream.index()
		};
		Ok(Self {
			output,
			encoder,
			backend,
			stream_index,
			encoder_time_base,
			stream_time_base: encoder_time_base,
			audio: Vec::new(),
		})
	}

	fn write_audio(&mut self) -> Result<()> {
		for track in &mut self.audio {
			track.write(&mut self.output)?;
		}
		Ok(())
	}

	fn recv_frame<T>(&mut self, receiver: &Receiver<T>) -> Result<Option<T>> {
		if self.audio.is_empty() {
			return Ok(receiver.recv().ok());
		}
		loop {
			self.write_audio()?;
			match receiver.recv_timeout(Duration::from_millis(20)) {
				Ok(frame) => return Ok(Some(frame)),
				Err(RecvTimeoutError::Disconnected) => return Ok(None),
				Err(RecvTimeoutError::Timeout) => {}
			}
		}
	}

	fn write_frame(&mut self, frame: &Frame, pts: i64) -> Result<()> {
		match &mut self.backend {
			ActiveBackend::Software(converter) => {
				let mut converted = converter.convert(frame)?;
				converted.set_pts(Some(pts));
				let result = self.encoder.send_frame(&converted);
				converter.recycle(converted);
				result?;
			}
			ActiveBackend::Vaapi(frames) => {
				let source = if frames.uses_dmabuf() {
					frames.import_dmabuf(frame, pts)?
				} else {
					let mut source = packed_frame(frame)?;
					source.set_pts(Some(pts));
					source
				};
				let hardware = frames.process(&source)?;
				self.encoder.send_frame(&hardware)?;
			}
		}
		self.write_packets()
	}

	fn write_composite_frame(&mut self, input: &[(Frame, usize)], pts: i64) -> Result<()> {
		let ActiveBackend::Vaapi(frames) = &mut self.backend else {
			return Err(anyhow!("GPU composition requires the VAAPI encoder"));
		};
		let mut hardware = frames.process_composite(input, pts)?;
		hardware.set_pts(Some(pts));
		self.encoder.send_frame(&hardware)?;
		self.write_packets()
	}

	fn write_pipewire_frame(
		&mut self,
		capture: &mut pipewire::CapturedFrame,
		pts: i64,
	) -> Result<()> {
		let result = self.write_frame(&capture.frame, pts);
		if matches!(&self.backend, ActiveBackend::Vaapi(frames) if frames.uses_dmabuf()) {
			capture.wait_for_gpu()?;
		}
		result
	}

	fn write_packets(&mut self) -> Result<()> {
		let mut packet = Packet::empty();
		loop {
			match self.encoder.receive_packet(&mut packet) {
				Ok(()) => {
					packet.set_stream(self.stream_index);
					packet.rescale_ts(self.encoder_time_base, self.stream_time_base);
					packet.write_interleaved(&mut self.output)?;
				}
				Err(ffmpeg::Error::Other {
					errno: ffmpeg::error::EAGAIN,
				})
				| Err(ffmpeg::Error::Eof) => break,
				Err(error) => return Err(error.into()),
			}
		}
		Ok(())
	}

	fn finish(mut self) -> Result<()> {
		for track in &mut self.audio {
			track.stop()?;
		}
		self.encoder.send_eof()?;
		self.write_packets()?;
		for track in &mut self.audio {
			track.finish(&mut self.output)?;
		}
		self.output.write_trailer()?;
		Ok(())
	}
}

fn align_chroma(value: u32) -> u32 {
	(value + 1) & !1
}

fn set_stream_cropping(
	stream: &mut ffmpeg::format::stream::StreamMut<'_>,
	bottom: u32,
	right: u32,
) -> Result<()> {
	if bottom == 0 && right == 0 {
		return Ok(());
	}
	let side_data = unsafe {
		let parameters = (*stream.as_mut_ptr()).codecpar;
		ffmpeg::ffi::av_packet_side_data_new(
			&mut (*parameters).coded_side_data,
			&mut (*parameters).nb_coded_side_data,
			ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_FRAME_CROPPING,
			16,
			0,
		)
	};
	if side_data.is_null() {
		return Err(anyhow!(
			"failed to allocate encoded frame cropping metadata"
		));
	}
	let values = [0_u32, bottom, 0, right];
	let data = unsafe { std::slice::from_raw_parts_mut((*side_data).data, 16) };
	for (chunk, value) in data.chunks_exact_mut(4).zip(values) {
		chunk.copy_from_slice(&value.to_le_bytes());
	}
	Ok(())
}

pub(crate) fn run_single_encoding_pipeline(
	output_path: PathBuf,
	frame_receiver: crossbeam_channel::Receiver<FrameMessage>,
	return_sender: crossbeam_channel::Sender<usize>,
	recording_config: RecordingConfig,
) -> Result<()> {
	let (first, first_slot) = frame_receiver
		.recv()
		.map_err(|_| anyhow!("capture ended before the first frame"))?
		.into_frame()?;
	let mut writer = VideoWriter::new(&output_path, &first, &recording_config)?;
	let mut timeline = TimestampTimeline::new(recording_config.fps);
	if let Some(pts) = timeline.pts(first.timestamp) {
		writer.write_frame(&first, pts)?;
	}
	let _ = return_sender.send(first_slot);

	while let Some(message) = writer.recv_frame(&frame_receiver)? {
		let (frame, slot) = match message.into_frame() {
			Ok(frame) => frame,
			Err(error) => {
				eprintln!("Recording interrupted: {error:#}");
				break;
			}
		};
		let result = if let Some(pts) = timeline.pts(frame.timestamp) {
			writer.write_frame(&frame, pts)
		} else {
			Ok(())
		};
		let _ = return_sender.send(slot);
		result?;
	}
	writer.finish()
}

fn run_frame_encoding_pipeline(
	output_path: PathBuf,
	frame_receiver: crossbeam_channel::Receiver<pipewire::CapturedFrame>,
	recording_config: RecordingConfig,
) -> Result<()> {
	let mut first = frame_receiver
		.recv()
		.map_err(|_| anyhow!("capture ended before the first frame"))?;
	let mut writer = VideoWriter::new(&output_path, &first.frame, &recording_config)?;
	let mut timeline = TimestampTimeline::new(recording_config.fps);
	if let Some(pts) = timeline.pts(first.frame.timestamp) {
		writer.write_pipewire_frame(&mut first, pts)?;
	}
	drop(first);
	while let Some(mut frame) = writer.recv_frame(&frame_receiver)? {
		if let Some(pts) = timeline.pts(frame.frame.timestamp) {
			writer.write_pipewire_frame(&mut frame, pts)?;
		}
	}
	writer.finish()
}

pub(crate) use pipewire::run_pipewire_encoding_pipeline;

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_composite_encoding_pipeline(
	output_path: PathBuf,
	region: LogicalRegion,
	max_scale: i32,
	placements: Vec<LogicalRegion>,
	frame_receivers: Vec<crossbeam_channel::Receiver<FrameMessage>>,
	return_senders: Vec<crossbeam_channel::Sender<usize>>,
	recording_config: RecordingConfig,
) -> Result<()> {
	let width = region.size.width * max_scale as u32;
	let height = region.size.height * max_scale as u32;
	let mut composite = None;
	let mut gpu_frames: Option<Vec<(Frame, usize)>> = None;
	let mut composite_outputs: Vec<CompositeOutput> = placements
		.iter()
		.map(|output| {
			CompositeOutput::new(
				(i64::from(output.position.x) - i64::from(region.position.x))
					* i64::from(max_scale),
				(i64::from(output.position.y) - i64::from(region.position.y))
					* i64::from(max_scale),
				output.size.width * max_scale as u32,
				output.size.height * max_scale as u32,
			)
		})
		.collect();
	let mut pending: Vec<Option<(Frame, usize)>> =
		(0..frame_receivers.len()).map(|_| None).collect();
	let mut writer: Option<VideoWriter> = None;
	let mut timeline = TimestampTimeline::new(recording_config.fps);
	let mut select = crossbeam_channel::Select::new();
	for receiver in &frame_receivers {
		select.recv(receiver);
	}

	let frame_interval =
		Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(recording_config.fps.max(1))));
	let mut flush_at: Option<(Instant, Duration)> = None;
	let has_audio = recording_config.audio.is_some() || recording_config.mic.is_some();
	let mut active = frame_receivers.len();
	let mut interrupted = false;
	while active != 0 {
		if let Some(writer) = &mut writer {
			writer.write_audio()?;
		}
		let operation = if has_audio {
			let audio_deadline = Instant::now() + Duration::from_millis(20);
			select
				.select_deadline(flush_at.map_or(audio_deadline, |(at, _)| at.min(audio_deadline)))
		} else if let Some((deadline, _)) = flush_at {
			select.select_deadline(deadline)
		} else {
			Ok(select.select())
		};
		let timestamp = match operation {
			Ok(operation) => {
				let index = operation.index();
				let Ok(message) = operation.recv(&frame_receivers[index]) else {
					select.remove(index);
					active -= 1;
					continue;
				};
				let (frame, slot) = match message.into_frame() {
					Ok(frame) => frame,
					Err(error) if writer.is_some() => {
						eprintln!("Recording interrupted: {error:#}");
						interrupted = true;
						break;
					}
					Err(error) => return Err(error),
				};
				let timestamp = frame.timestamp;
				if let Some((_, previous_slot)) = pending[index].replace((frame, slot)) {
					let _ = return_senders[index].send(previous_slot);
				}
				timestamp
			}
			Err(_) => {
				let Some((deadline, timestamp)) = flush_at else {
					continue;
				};
				if Instant::now() < deadline {
					continue;
				}
				timestamp
			}
		};
		let pts = if writer.is_some() {
			let Some(pts) = timeline.pts(timestamp) else {
				if flush_at.is_none()
					&& let Some(timestamp) = timeline.next_timestamp()
				{
					flush_at = Some((Instant::now() + frame_interval, timestamp));
				}
				continue;
			};
			Some(pts)
		} else {
			None
		};
		flush_at = None;
		if writer.is_none() {
			if pending.iter().any(Option::is_none) {
				continue;
			}
			if pending
				.iter()
				.flatten()
				.all(|(frame, _)| matches!(frame.data, FrameData::DmaBuf(_)))
				&& recording_config.vaapi_device.is_some()
			{
				let initial: Vec<_> = pending.iter().flatten().cloned().collect();
				let setup = |direct| -> Result<VideoWriter> {
					let config = RecordingConfig {
						backend: EncoderBackend::Vaapi,
						..recording_config.clone()
					};
					let mut encoder = VideoWriter::new_with_input(
						&output_path,
						VideoInput::Composite {
							width,
							height,
							tiles: &composite_outputs,
							frames: &initial,
							direct,
						},
						&config,
					)
					.context("open VAAPI composite encoder")?;
					encoder
						.write_composite_frame(&initial, 0)
						.context("encode VAAPI composite")?;
					Ok(encoder)
				};
				match setup(true).or_else(|_error| {
					#[cfg(debug_assertions)]
					eprintln!("Direct VAAPI composition fallback: {_error:#}");
					setup(false)
				}) {
					Ok(encoder) => {
						timeline.pts(timestamp);
						pending.iter_mut().for_each(|frame| *frame = None);
						gpu_frames = Some(initial);
						writer = Some(encoder);
						continue;
					}
					Err(_error) => {
						#[cfg(debug_assertions)]
						eprintln!("VAAPI composition fallback: {_error:#}");
					}
				}
			}
			composite = Some(cpu_canvas(width, height));
		}
		if let Some(frames) = &mut gpu_frames {
			for ((current, next), sender) in
				frames.iter_mut().zip(&mut pending).zip(&return_senders)
			{
				if let Some(next) = next.take() {
					wait_for_composition(&current.0)?;
					let previous = std::mem::replace(current, next);
					let _ = sender.send(previous.1);
				}
			}
			if let (Some(writer), Some(pts)) = (&mut writer, pts) {
				writer.write_composite_frame(frames, pts)?;
			}
			continue;
		}

		for (index, pending_frame) in pending.iter_mut().enumerate() {
			if let Some((frame, slot)) = pending_frame.take() {
				let update_result = composite_outputs[index].update(&frame);
				let _ = return_senders[index].send(slot);
				update_result?;
			}
		}
		if composite_outputs
			.iter()
			.any(|output| output.video.is_none())
		{
			continue;
		}
		let composite = composite
			.as_mut()
			.ok_or_else(|| anyhow!("missing CPU composite"))?;
		let FrameData::Owned(data) = &mut composite.data else {
			return Err(anyhow!("composite frame does not own its canvas"));
		};
		let canvas = std::sync::Arc::get_mut(data)
			.ok_or_else(|| anyhow!("composite frame canvas is still in use"))?;
		for index in 0..composite_outputs.len() {
			let (previous, current) = composite_outputs.split_at_mut(index);
			let output = &mut current[0];
			if output.dirty
				|| previous
					.iter()
					.any(|other| other.dirty && output.overlaps(other))
			{
				output.blit(canvas, width, height)?;
				output.dirty = true;
			}
		}
		for output in &mut composite_outputs {
			output.dirty = false;
		}
		composite.timestamp = timestamp;
		let writer = match &mut writer {
			Some(writer) => writer,
			None => writer.insert(VideoWriter::new(
				&output_path,
				composite,
				&recording_config,
			)?),
		};
		if let Some(pts) = pts.or_else(|| timeline.pts(timestamp)) {
			writer.write_frame(composite, pts)?;
		}
	}

	if interrupted
		&& let Some(pts) = timeline.interruption_pts()
		&& let Some(writer) = &mut writer
	{
		let result = if let Some(frames) = &gpu_frames {
			writer.write_composite_frame(frames, pts)
		} else if let Some(frame) = &composite {
			writer.write_frame(frame, pts)
		} else {
			Ok(())
		};
		if let Err(error) = result {
			eprintln!("Could not extend the last video frame: {error:#}");
		}
	}

	release_pending(&mut pending, &return_senders);
	if let Some(frames) = gpu_frames {
		for ((frame, slot), sender) in frames.into_iter().zip(&return_senders) {
			wait_for_composition(&frame)?;
			let _ = sender.send(slot);
		}
	}
	match writer {
		Some(writer) => writer.finish(),
		None => Err(anyhow!(
			"capture ended before a composite frame was available"
		)),
	}
}

fn cpu_canvas(width: u32, height: u32) -> Frame {
	Frame::from_owned(
		vec![0; width as usize * height as usize * 4],
		crate::FrameFormat {
			format: crate::PixelFormat::Abgr8888,
			width: width as i32,
			height: height as i32,
			stride: width as i32 * 4,
		},
		crate::Transform::Normal,
		Duration::ZERO,
	)
}

fn wait_for_composition(frame: &Frame) -> Result<()> {
	if let FrameData::DmaBuf(buffer) = &frame.data {
		buffer.wait_writable()?;
	}
	Ok(())
}

fn release_pending(
	pending: &mut [Option<(Frame, usize)>],
	returns: &[crossbeam_channel::Sender<usize>],
) {
	for (entry, sender) in pending.iter_mut().zip(returns) {
		if let Some((_, slot)) = entry.take() {
			let _ = sender.send(slot);
		}
	}
}

struct CompositeOutput {
	converter: FrameConverter,
	video: Option<ffmpeg::frame::Video>,
	x: i64,
	y: i64,
	width: u32,
	height: u32,
	dirty: bool,
}

impl CompositeOutput {
	fn new(x: i64, y: i64, width: u32, height: u32) -> Self {
		Self {
			converter: FrameConverter::new(width, height, Pixel::RGBA),
			video: None,
			x,
			y,
			width,
			height,
			dirty: false,
		}
	}

	fn update(&mut self, frame: &Frame) -> Result<()> {
		if let Some(previous) = self.video.take() {
			self.converter.recycle(previous);
		}
		self.video = Some(self.converter.convert(frame)?);
		self.dirty = true;
		Ok(())
	}

	fn overlaps(&self, other: &Self) -> bool {
		self.x < other.x + i64::from(other.width)
			&& other.x < self.x + i64::from(self.width)
			&& self.y < other.y + i64::from(other.height)
			&& other.y < self.y + i64::from(self.height)
	}

	fn blit(&self, canvas: &mut [u8], width: u32, height: u32) -> Result<()> {
		let video = self
			.video
			.as_ref()
			.ok_or_else(|| anyhow!("missing composite frame"))?;
		let x = self.x.max(0);
		let y = self.y.max(0);
		let right = (self.x + i64::from(self.width)).min(i64::from(width));
		let bottom = (self.y + i64::from(self.height)).min(i64::from(height));
		if right <= x || bottom <= y {
			return Ok(());
		}
		let row_bytes = (right - x) as usize * 4;
		let source_stride = video.stride(0);
		let dest_stride = width as usize * 4;
		let data = video.data(0);
		for row in y..bottom {
			let source = (row - self.y) as usize * source_stride + (x - self.x) as usize * 4;
			let dest = row as usize * dest_stride + x as usize * 4;
			canvas[dest..dest + row_bytes].copy_from_slice(&data[source..source + row_bytes]);
		}
		Ok(())
	}
}
