use std::collections::VecDeque;
use std::io::Cursor;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, TryRecvError, TrySendError};
use ffmpeg::{ChannelLayout, Dictionary, Packet, Rational, codec, format::Sample, frame};
use ffmpeg_next as ffmpeg;
use pipewire as pw;
use pw::properties::properties;
use pw::spa::{
	self,
	param::audio::{AudioFormat, AudioInfoRaw},
	pod::Pod,
};

use super::pipewire::PipeWireBuffer;
use crate::ContainerFormat;

const RATE: u32 = 48_000;
const TIME_BASE: Rational = Rational(1, RATE as i32);
const MAX_STARTUP: Duration = Duration::from_secs(3);
type Stereo = (f32, f32);

struct Chunk {
	start: Instant,
	samples: Vec<Stereo>,
}

pub(super) struct Capture {
	chunks: Receiver<Chunk>,
	stop: pw::channel::Sender<()>,
	thread: Option<JoinHandle<Result<()>>>,
}

impl Capture {
	pub(super) fn new(target: &str, monitor: bool) -> Result<Self> {
		let title = track_title(monitor);
		let (sender, chunks) = crossbeam_channel::bounded(512);
		let (stop, stop_receiver) = pw::channel::channel();
		let target = target.to_owned();
		let thread = std::thread::Builder::new()
			.name(format!("framr-{title}"))
			.spawn(move || capture(title, &target, monitor, sender, stop_receiver))?;
		Ok(Self {
			chunks,
			stop,
			thread: Some(thread),
		})
	}

	fn stop(&mut self) -> Result<()> {
		let _ = self.stop.send(());
		if let Some(thread) = self.thread.take() {
			thread
				.join()
				.map_err(|_| anyhow!("Audio capture thread panicked"))??;
		}
		Ok(())
	}
}

impl Drop for Capture {
	fn drop(&mut self) {
		let _ = self.stop();
	}
}

fn capture(
	title: &str,
	target: &str,
	monitor: bool,
	sender: crossbeam_channel::Sender<Chunk>,
	stop: pw::channel::Receiver<()>,
) -> Result<()> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None)?;
	let context = pw::context::ContextRc::new(&mainloop, None)?;
	let core = context
		.connect_rc(None)
		.context("Failed to connect to PipeWire for audio capture")?;
	let mut props = properties! {
		*pw::keys::MEDIA_TYPE => "Audio",
		*pw::keys::MEDIA_CATEGORY => "Capture",
		*pw::keys::MEDIA_ROLE => "Screen",
		*pw::keys::MEDIA_NAME => title,
	};
	if monitor {
		props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
	}
	if !target.is_empty() {
		props.insert("target.object", target);
		props.insert("node.dont-fallback", "true");
		props.insert(*pw::keys::NODE_DONT_RECONNECT, "true");
	}

	let stream = pw::stream::StreamBox::new(&core, "FramR audio", props)?;
	let error = std::rc::Rc::new(std::cell::RefCell::new(None));
	let error_state = error.clone();
	let error_process = error.clone();
	let state_loop = mainloop.downgrade();
	let process_loop = mainloop.downgrade();
	let _listener = stream
		.add_local_listener_with_user_data(sender)
		.state_changed(move |_, _, old, new| {
			let message = match new {
				pw::stream::StreamState::Error(error) => error,
				pw::stream::StreamState::Unconnected
					if matches!(
						old,
						pw::stream::StreamState::Streaming | pw::stream::StreamState::Paused
					) =>
				{
					"PipeWire source disconnected".to_owned()
				}
				_ => return,
			};
			*error_state.borrow_mut() = Some(message);
			if let Some(mainloop) = state_loop.upgrade() {
				mainloop.quit();
			}
		})
		.process(move |stream, sender| {
			let Some(buffer) = PipeWireBuffer::dequeue(stream) else {
				return;
			};
			let Some((data, chunk)) = buffer.data() else {
				return;
			};
			let offset = chunk.offset as usize;
			let Some(bytes) = data.get(offset..offset.saturating_add(chunk.size as usize)) else {
				return;
			};
			if bytes.is_empty() {
				return;
			}
			let samples: Vec<_> = bytes
				.as_chunks::<8>()
				.0
				.iter()
				.map(|&[a, b, c, d, e, f, g, h]| {
					(
						f32::from_le_bytes([a, b, c, d]),
						f32::from_le_bytes([e, f, g, h]),
					)
				})
				.collect();
			let duration = Duration::from_secs_f64(samples.len() as f64 / f64::from(RATE));
			let now = Instant::now();
			let start = now - (duration + stream_latency(stream));
			if let Err(err) = sender.try_send(Chunk { start, samples }) {
				if matches!(err, TrySendError::Full(_)) {
					*error_process.borrow_mut() = Some("Audio capture queue overrun".to_owned());
				}
				if let Some(mainloop) = process_loop.upgrade() {
					mainloop.quit();
				}
			}
		})
		.register()?;

	let mut info = AudioInfoRaw::new();
	info.set_format(AudioFormat::F32LE);
	info.set_rate(RATE);
	info.set_channels(2);
	let mut positions = [0; 64];
	positions[..2].copy_from_slice(&[
		spa::sys::SPA_AUDIO_CHANNEL_FL,
		spa::sys::SPA_AUDIO_CHANNEL_FR,
	]);
	info.set_position(positions);
	let format = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
		id: spa::param::ParamType::EnumFormat.as_raw(),
		properties: info.into(),
	};
	let bytes = spa::pod::serialize::PodSerializer::serialize(
		Cursor::new(Vec::new()),
		&spa::pod::Value::Object(format),
	)?
	.0
	.into_inner();
	let pod = Pod::from_bytes(&bytes).ok_or_else(|| anyhow!("Invalid PipeWire audio format"))?;
	stream.connect(
		spa::utils::Direction::Input,
		None,
		pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
		&mut [pod],
	)?;
	let stop_loop = mainloop.clone();
	let _stop = stop.attach(mainloop.loop_(), move |_| stop_loop.quit());
	mainloop.run();
	if let Some(error) = error.borrow_mut().take() {
		bail!("{title}: {error}");
	}
	Ok(())
}

fn stream_latency(stream: &pw::stream::Stream) -> Duration {
	let mut time = std::mem::MaybeUninit::<pw::sys::pw_time>::zeroed();
	let status = unsafe {
		pw::sys::pw_stream_get_time_n(
			stream.as_raw_ptr(),
			time.as_mut_ptr(),
			std::mem::size_of::<pw::sys::pw_time>(),
		)
	};
	if status < 0 {
		return Duration::ZERO;
	}
	let time = unsafe { time.assume_init() };
	let delay =
		time.delay.max(0) as f64 * f64::from(time.rate.num) / f64::from(time.rate.denom.max(1));
	Duration::from_secs_f64((delay + time.buffered as f64 / f64::from(RATE)).min(2.0))
}

fn track_title(monitor: bool) -> &'static str {
	if monitor {
		"System audio"
	} else {
		"Microphone"
	}
}

pub(super) struct Track {
	capture: Capture,
	encoder: ffmpeg::encoder::audio::Encoder,
	pending: VecDeque<Stereo>,
	origin: Instant,
	title: &'static str,
	stream: usize,
	next_pts: i64,
	received: bool,
}

impl Track {
	pub(super) fn new(
		output: &mut ffmpeg::format::context::Output,
		container: ContainerFormat,
		origin: Instant,
		capture: Capture,
		monitor: bool,
	) -> Result<Self> {
		let title = track_title(monitor);
		let (name, sample_type) = if container == ContainerFormat::WebM {
			("libopus", ffmpeg::format::sample::Type::Packed)
		} else {
			("aac", ffmpeg::format::sample::Type::Planar)
		};
		let codec = ffmpeg::encoder::find_by_name(name)
			.ok_or_else(|| anyhow!("FFmpeg audio encoder {name} is unavailable"))?;
		let mut encoder = codec::context::Context::new_with_codec(codec)
			.encoder()
			.audio()?;
		encoder.set_rate(RATE as i32);
		encoder.set_channel_layout(ChannelLayout::STEREO);
		encoder.set_format(Sample::F32(sample_type));
		encoder.set_time_base(TIME_BASE);
		encoder.set_bit_rate(128_000);
		if output
			.format()
			.flags()
			.contains(ffmpeg::format::Flags::GLOBAL_HEADER)
		{
			encoder.set_flags(codec::Flags::GLOBAL_HEADER);
		}
		let encoder = encoder.open_as(codec)?;
		if encoder.frame_size() == 0 {
			bail!("FFmpeg audio encoder {name} has no fixed frame size");
		}
		let mut stream = output.add_stream(codec)?;
		stream.set_parameters(&encoder);
		stream.set_time_base(TIME_BASE);
		let mut metadata = Dictionary::new();
		metadata.set("title", title);
		metadata.set("handler_name", title);
		stream.set_metadata(metadata);
		let stream = stream.index();
		Ok(Self {
			capture,
			encoder,
			pending: VecDeque::new(),
			origin,
			title,
			stream,
			next_pts: 0,
			received: false,
		})
	}

	pub(super) fn write(&mut self, output: &mut ffmpeg::format::context::Output) -> Result<()> {
		loop {
			match self.capture.chunks.try_recv() {
				Ok(chunk) => self.write_chunk(chunk, output)?,
				Err(TryRecvError::Empty) => break,
				Err(TryRecvError::Disconnected) => {
					self.capture.stop()?;
					bail!("{} stopped unexpectedly", self.title);
				}
			}
		}
		if !self.received && self.origin.elapsed() > MAX_STARTUP {
			bail!("No samples from {}. Check the PipeWire device.", self.title);
		}
		Ok(())
	}

	fn write_chunk(
		&mut self,
		chunk: Chunk,
		output: &mut ffmpeg::format::context::Output,
	) -> Result<()> {
		let (elapsed, sign) = if chunk.start < self.origin {
			(self.origin - chunk.start, -1)
		} else {
			(chunk.start - self.origin, 1)
		};
		let pts = (elapsed.as_secs_f64() * f64::from(RATE)).round() as i64 * sign;
		let difference = pts - (self.next_pts + self.pending.len() as i64);
		let tolerance = if self.received {
			i64::from(RATE) / 25
		} else {
			0
		};
		let mut skip = 0;
		if difference > tolerance {
			self.pending
				.resize(self.pending.len() + difference as usize, (0.0, 0.0));
		} else if difference < -tolerance {
			skip = difference.unsigned_abs() as usize;
		}
		self.received = true;
		self.pending.extend(chunk.samples.into_iter().skip(skip));
		let size = self.encoder.frame_size() as usize;
		while self.pending.len() >= size {
			self.encode(output, size)?;
		}
		Ok(())
	}

	fn encode(&mut self, output: &mut ffmpeg::format::context::Output, count: usize) -> Result<()> {
		let mut frame = frame::Audio::new(self.encoder.format(), count, ChannelLayout::STEREO);
		frame.set_rate(RATE);
		frame.set_pts(Some(self.next_pts));
		if self.encoder.format().is_planar() {
			let samples = self.pending.drain(..count).collect::<Vec<_>>();
			for (plane, channel) in [0, 1].into_iter().enumerate() {
				for (dest, &(left, right)) in frame.plane_mut::<f32>(plane).iter_mut().zip(&samples)
				{
					*dest = if channel == 0 { left } else { right };
				}
			}
		} else {
			for (dest, sample) in frame
				.plane_mut::<Stereo>(0)
				.iter_mut()
				.zip(self.pending.drain(..count))
			{
				*dest = sample;
			}
		}
		self.next_pts += count as i64;
		self.encoder.send_frame(&frame)?;
		self.write_packets(output)
	}

	fn write_packets(&mut self, output: &mut ffmpeg::format::context::Output) -> Result<()> {
		let time_base = output
			.stream(self.stream)
			.ok_or_else(|| anyhow!("FFmpeg audio stream disappeared"))?
			.time_base();
		let mut packet = Packet::empty();
		loop {
			match self.encoder.receive_packet(&mut packet) {
				Ok(()) => {
					packet.set_stream(self.stream);
					packet.rescale_ts(TIME_BASE, time_base);
					packet.write_interleaved(output)?;
				}
				Err(ffmpeg::Error::Other {
					errno: ffmpeg::error::EAGAIN,
				})
				| Err(ffmpeg::Error::Eof) => return Ok(()),
				Err(error) => return Err(error.into()),
			}
		}
	}

	pub(super) fn stop(&mut self) -> Result<()> {
		self.capture.stop()
	}

	pub(super) fn finish(&mut self, output: &mut ffmpeg::format::context::Output) -> Result<()> {
		while let Ok(chunk) = self.capture.chunks.try_recv() {
			self.write_chunk(chunk, output)?;
		}
		if !self.received {
			bail!("No samples from {}. Check the PipeWire device.", self.title);
		}
		if !self.pending.is_empty() {
			self.encode(output, self.pending.len())?;
		}
		self.encoder.send_eof()?;
		self.write_packets(output)
	}
}
