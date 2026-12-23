use anyhow::Result;
use libframr::{FramrConnection, RecordingConfig};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::app::capture::resolve_output;
use crate::app::output;
use crate::cli::Cli;
use crate::config::{AppConfig, NotificationKind};
use crate::pidfile;
#[cfg(feature = "annotations")]
use crate::selection;

pub fn get_recording_config(cli: &Cli, cfg: Option<&AppConfig>) -> RecordingConfig {
	let base_config = cfg.map(|c| c.recording.clone()).unwrap_or_default();

	RecordingConfig {
		encoder: cli.encoder.unwrap_or(base_config.encoder),
		container: cli.container.unwrap_or(base_config.container),
		bitrate: cli.bitrate.unwrap_or(base_config.bitrate),
		fps: cli.fps.unwrap_or(base_config.fps),
		keyframe_interval: cli
			.keyframe_interval
			.unwrap_or(base_config.keyframe_interval),
		threads: cli.threads.filter(|&t| t != 0).or(base_config.threads),
		tune: cli.tune.unwrap_or(base_config.tune),
		speed: cli.speed.unwrap_or(base_config.speed),
		backend: cli.encoder_backend.unwrap_or(base_config.backend),
		vaapi_device: cli.vaapi_device.clone().or(base_config.vaapi_device),
		audio: cli.audio.clone().or(base_config.audio),
		mic: cli.mic.clone().or(base_config.mic),
	}
}

pub fn record(
	cli: &Cli,
	cfg: Option<&AppConfig>,
	is_upload_action: bool,
) -> Result<Option<(PathBuf, String)>> {
	let Some(control) = pidfile::RecordingLock::try_acquire()? else {
		return Ok(None);
	};

	if cli.output.as_deref().is_some_and(|o| o.as_os_str() == "-") {
		anyhow::bail!("Recordings cannot be written to stdout");
	}

	let mut recording_config = get_recording_config(cli, cfg);
	recording_config.container = output::media_format(
		cli,
		cli.container,
		recording_config.container,
		"--container",
	)?;
	if recording_config.container == libframr::ContainerFormat::WebM
		&& !matches!(
			recording_config.encoder,
			libframr::VideoEncoder::AV1 | libframr::VideoEncoder::VP9
		) {
		anyhow::bail!("webm only supports av1 or vp9 encoder (use --encoder av1/vp9)");
	}

	if let Some(secs) = cli.delay
		&& control.wait(Some(Duration::from_secs(secs)), None)?
	{
		return Ok(None);
	}

	let conn = FramrConnection::new()?;
	let ext = recording_config.container.as_str();
	let filename = resolve_output(cli, &format!("recording_%Y-%m-%d_%H-%M-%S.{ext}"), ext)?;
	let upload_only = is_upload_action && cli.output.is_none();
	let destination = match &cli.output {
		Some(dir) => dir.join(&filename),
		None => filename.clone(),
	};
	let file = if upload_only {
		tempfile::Builder::new()
			.prefix("framr-")
			.suffix(&format!(".{ext}"))
			.tempfile()?
	} else {
		output::stage(&destination, cli)?
	};
	let path = file.path().to_path_buf();

	if control.wait(Some(Duration::ZERO), None)? {
		return Ok(None);
	}
	let handle = if cli.all_screens {
		conn.start_recording_all(cli.cursor, path, recording_config)?
	} else if let Some(screen_num) = cli.screen {
		let output = conn.get_output(screen_num)?;
		conn.start_recording(&output, None, cli.cursor, path, recording_config)?
	} else if cli.last {
		let region = crate::app::load_last_region()?;
		conn.start_recording_region(&region, cli.cursor, path, recording_config)?
	} else {
		#[cfg(feature = "annotations")]
		let handle = {
			let mut selection_cfg = cfg.map(|c| c.selection).unwrap_or_default();
			selection_cfg.show_toolbar = false;
			let ui = selection::SelectionUI::new(selection_cfg, cli.cursor)?;
			let Some((region, _, _)) = ui.run(false, Some(&control))? else {
				return Ok(None);
			};
			crate::app::save_last_region(&region);
			conn.start_recording_region(&region, cli.cursor, path, recording_config)?
		};
		#[cfg(not(feature = "annotations"))]
		let handle = {
			let screen_num = cfg.and_then(|c| c.default_screen).unwrap_or(0);
			let output = conn.get_output(screen_num)?;
			conn.start_recording(&output, None, cli.cursor, path, recording_config)?
		};
		handle
	};

	let recording_label = if upload_only {
		file.path()
	} else {
		&destination
	};
	println!(
		"Recording to {}... Press Ctrl+C to stop.",
		recording_label.display()
	);
	let _ = crate::utils::notify::send_notification(
		"Recording Started",
		&format!("Recording to {}", destination.display()),
		None,
		cli.silent || cfg.is_some_and(|cfg| cfg.notification_is_silent(NotificationKind::Video)),
	);

	let stop = (|| -> Result<()> {
		let deadline = cli
			.duration
			.map(|secs| {
				Instant::now()
					.checked_add(Duration::from_secs(secs))
					.ok_or_else(|| anyhow::anyhow!("Recording duration is too large"))
			})
			.transpose()?;
		loop {
			let remaining =
				deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
			if remaining == Some(Duration::ZERO) {
				println!("\nDuration reached, stopping recording...");
				break;
			}
			let interval = Duration::from_millis(100);
			if control.wait(
				Some(remaining.map_or(interval, |remaining| remaining.min(interval))),
				None,
			)? {
				println!("\nStopping recording...");
				break;
			}
			if handle.pipeline_thread.is_finished() {
				println!("\nRecording stopped unexpectedly.");
				break;
			}
		}
		Ok(())
	})();

	let _ = handle.stop_sender.send(());
	handle
		.pipeline_thread
		.join()
		.map_err(|_| anyhow::anyhow!("Pipeline thread panicked"))??;
	stop?;

	let (path, name) = if upload_only {
		let (_, path) = file.keep()?;
		(path, filename)
	} else {
		let path = output::publish(file, &destination, cli)?;
		let name = PathBuf::from(path.file_name().unwrap_or(filename.as_os_str()));
		(path, name)
	};
	Ok(Some((path, name.to_string_lossy().into_owned())))
}
